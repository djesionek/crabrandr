use crabrandr_core::model::{OutputSettings, Position, RequestedMode, Rotation, Scale};

use super::*;

fn rect(x: i64, y: i64, w: i64, h: i64) -> Rect {
    Rect { x, y, w, h }
}

fn hd(x: i64, y: i64) -> Rect {
    rect(x, y, 1920, 1080)
}

fn settings(width: u32, height: u32, rotation: Rotation, scale: Scale) -> OutputSettings {
    OutputSettings {
        mode: RequestedMode {
            width,
            height,
            refresh: None,
            interlaced: false,
        },
        position: Position::default(),
        rotation,
        reflection: Default::default(),
        scale,
        primary: false,
    }
}

#[test]
fn rotation_and_scale_change_what_an_output_covers() {
    let one = Scale::ONE;
    for (rotation, scale, size) in [
        (Rotation::Normal, one, (1920, 1080)),
        (Rotation::Inverted, one, (1920, 1080)),
        (Rotation::Left, one, (1080, 1920)),
        (Rotation::Right, one, (1080, 1920)),
        (Rotation::Normal, Scale::uniform(2.0).unwrap(), (3840, 2160)),
        // The factors apply to the screen's directions, after the rotation.
        (Rotation::Left, Scale::new(2.0, 0.5).unwrap(), (2160, 960)),
        // 1080 * 0.8 in 16.16 is a little above 864: rounded up.
        (Rotation::Normal, Scale::uniform(0.8).unwrap(), (1537, 865)),
    ] {
        assert_eq!(
            footprint(&settings(1920, 1080, rotation, scale)),
            size,
            "{rotation:?} {scale:?}"
        );
    }
}

const CANVAS: (f64, f64) = (800.0, 500.0);

/// Every output of the arrangement, and a place next to each side of all of them, is on
/// the canvas.
fn assert_fits(rects: &[Rect]) {
    let view = Viewport::fit(rects, CANVAS);
    let left = rects.iter().map(|r| r.x).min().unwrap();
    let top = rects.iter().map(|r| r.y).min().unwrap();
    let right = rects.iter().map(|r| r.right()).max().unwrap();
    let bottom = rects.iter().map(|r| r.bottom()).max().unwrap();
    let w = rects.iter().map(|r| r.w).max().unwrap();
    let h = rects.iter().map(|r| r.h).max().unwrap();
    let min = view.point_to_canvas(((left - w) as f64, (top - h) as f64));
    let max = view.point_to_canvas(((right + w) as f64, (bottom + h) as f64));
    let eps = 1e-6;
    assert!(min.0 >= -eps && min.1 >= -eps, "{min:?}");
    assert!(
        max.0 <= CANVAS.0 + eps && max.1 <= CANVAS.1 + eps,
        "{max:?}"
    );
    // Centred, and as large as it can be.
    assert!((min.0 + max.0 - CANVAS.0).abs() < eps);
    assert!((min.1 + max.1 - CANVAS.1).abs() < eps);
    assert!(max.0 - min.0 >= CANVAS.0 - eps || max.1 - min.1 >= CANVAS.1 - eps);
}

#[test]
fn outputs_are_fitted_into_the_canvas() {
    assert_fits(&[hd(0, 0)]);
    assert_fits(&[hd(0, 0), hd(1920, 0)]);
    assert_fits(&[hd(0, 0), hd(0, 0)]);
    assert_fits(&[hd(-1920, -1080), hd(0, 0)]);
    assert_fits(&[rect(0, 0, 7680, 4320), rect(7680, 0, 640, 480)]);
    assert_fits(&[rect(0, 0, 1080, 1920), rect(1080, 0, 3840, 2160)]);
}

#[test]
fn outputs_are_drawn_to_one_scale() {
    let view = Viewport::fit(&[hd(0, 0), rect(1920, 0, 640, 480)], CANVAS);
    let (a, b) = (
        view.point_to_canvas((0.0, 0.0)),
        view.point_to_canvas((1920.0, 1080.0)),
    );
    assert!(((b.0 - a.0) / (b.1 - a.1) - 16.0 / 9.0).abs() < 1e-9);
    assert!((b.0 - a.0 - 1920.0 * view.scale).abs() < 1e-9);
    let back = view.point_to_screen(view.point_to_canvas((123.0, -456.0)));
    assert!((back.0 - 123.0).abs() < 1e-6 && (back.1 + 456.0).abs() < 1e-6);
}

#[test]
fn an_empty_screen_or_canvas_can_still_be_converted() {
    for view in [
        Viewport::fit(&[], CANVAS),
        Viewport::fit(&[hd(0, 0)], (0.0, 0.0)),
    ] {
        let (x, y) = view.point_to_screen((10.0, 10.0));
        assert!(x.is_finite() && y.is_finite(), "{view:?}");
    }
}

#[test]
fn hit_testing_finds_the_output_seen_at_a_point() {
    let rects = [hd(-1920, -200), hd(0, 0)];
    assert_eq!(hit(&rects, (-1.0, 0.0)), Some(0));
    assert_eq!(hit(&rects, (-1920.0, -200.0)), Some(0));
    // The left and top edges belong to an output, the others do not.
    assert_eq!(hit(&rects, (0.0, 0.0)), Some(1));
    assert_eq!(hit(&rects, (1920.0, 0.0)), None);
    assert_eq!(hit(&rects, (0.0, 1080.0)), None);
    assert_eq!(hit(&rects, (-1.0, 900.0)), None);
}

#[test]
fn the_smaller_and_then_the_later_output_is_on_top() {
    // A small output on a large one, listed first and last.
    let small = rect(100, 100, 640, 480);
    assert_eq!(hit(&[small, hd(0, 0)], (200.0, 200.0)), Some(0));
    assert_eq!(hit(&[hd(0, 0), small], (200.0, 200.0)), Some(1));
    assert_eq!(draw_order(&[small, hd(0, 0)]), [1, 0]);
    // Mirrored.
    assert_eq!(hit(&[hd(0, 0), hd(0, 0)], (200.0, 200.0)), Some(1));
}

#[test]
fn snaps_against_and_flush_with_the_edges_of_others() {
    let other = [hd(0, 0)];
    let small = |x, y| rect(x, y, 1280, 720);
    for (from, to) in [
        // Right of it, top edges flush.
        ((1950, 30), (1920, 0)),
        // Left of it, bottom edges flush.
        ((-1300, 380), (-1280, 360)),
        // Below it, left edges flush; above it, right edges flush.
        ((-40, 1100), (0, 1080)),
        ((660, -700), (640, -720)),
        // Onto it: mirrored.
        ((20, -20), (0, 0)),
        // Each direction on its own.
        ((1900, 200), (1920, 200)),
    ] {
        assert_eq!(snap(small(from.0, from.1), &other, 50), to, "{from:?}");
    }
}

#[test]
fn snapping_takes_the_nearest_edge() {
    let others = [hd(0, 0), rect(3900, 0, 1920, 1080)];
    assert_eq!(snap(hd(1950, 0), &others, 100), (1920, 0));
    assert_eq!(snap(hd(1965, 0), &others, 100), (1980, 0));
}

#[test]
fn nothing_snaps_beyond_the_threshold() {
    let other = [hd(0, 0)];
    for (x, y) in [(1971, 300), (400, 1131), (-1971, -500)] {
        assert_eq!(snap(hd(x, y), &other, 50), (x, y));
    }
    // Level with an edge, but far away in the other direction: no pull.
    assert_eq!(snap(hd(5000, 20), &other, 50), (5000, 20));
    assert_eq!(snap(hd(20, 5000), &other, 50), (20, 5000));
    assert_eq!(snap(hd(7, 9), &[], 50), (7, 9));
}

fn gap_of(a: usize, b: usize, from: (i64, i64), to: (i64, i64), apart: (i64, i64)) -> Finding {
    Finding::Gap {
        a,
        b,
        from,
        to,
        apart,
    }
}

#[test]
fn outputs_side_by_side_or_stacked_have_nothing_to_report() {
    assert_eq!(findings(&[]), []);
    assert_eq!(findings(&[hd(0, 0)]), []);
    assert_eq!(findings(&[hd(0, 0), hd(1920, 500)]), []);
    assert_eq!(findings(&[hd(0, 0), hd(-100, 1080)]), []);
    // Very different sizes, a rotated one among them.
    assert_eq!(
        findings(&[
            rect(0, 0, 1080, 1920),
            rect(1080, 0, 3840, 2160),
            rect(4920, 100, 640, 480)
        ]),
        []
    );
}

#[test]
fn mirrored_outputs_are_told_apart_from_overlapping_ones() {
    assert_eq!(findings(&[hd(0, 0), hd(0, 0)]), [Finding::Mirrored(0, 1)]);
    assert_eq!(
        findings(&[hd(0, 0), rect(0, 0, 1280, 720)]),
        [Finding::Overlap {
            a: 0,
            b: 1,
            area: rect(0, 0, 1280, 720)
        }]
    );
    assert_eq!(
        findings(&[hd(-1920, 0), hd(-1, 0)]),
        [Finding::Overlap {
            a: 0,
            b: 1,
            area: rect(-1, 0, 1, 1080)
        }]
    );
}

#[test]
fn a_single_pixel_between_two_outputs_is_a_gap() {
    assert_eq!(
        findings(&[hd(0, 0), hd(1921, 0)]),
        [gap_of(0, 1, (1920, 540), (1921, 540), (1, 0))]
    );
    assert_eq!(
        findings(&[hd(0, 1100), hd(0, 0)]),
        [gap_of(0, 1, (960, 1100), (960, 1080), (0, 20))]
    );
}

#[test]
fn diagonal_outputs_and_ones_touching_at_a_corner_have_a_gap() {
    assert_eq!(
        findings(&[hd(0, 0), hd(2000, 1180)]),
        [gap_of(0, 1, (1920, 1080), (2000, 1180), (80, 100))]
    );
    assert_eq!(
        findings(&[hd(0, 0), hd(1920, 1080)]),
        [gap_of(0, 1, (1920, 1080), (1920, 1080), (0, 0))]
    );
}

#[test]
fn a_gap_between_two_outputs_joined_by_a_third_is_still_shown() {
    let rects = [hd(0, 0), hd(2000, 0), rect(0, 1080, 3920, 1000)];
    assert_eq!(
        findings(&rects),
        [gap_of(0, 1, (1920, 540), (2000, 540), (80, 0))]
    );
}

#[test]
fn a_third_output_in_the_space_between_leaves_no_gap_of_the_outer_two() {
    assert_eq!(findings(&[hd(0, 0), hd(3840, 0), hd(1920, 0)]), []);
}

#[test]
fn a_part_cut_off_is_reported_once_at_its_closest_pair() {
    // Two pairs, diagonal to each other.
    let rects = [hd(0, 0), hd(1920, 0), hd(4000, 1200), hd(5920, 1200)];
    assert_eq!(
        findings(&rects),
        [gap_of(1, 2, (3840, 1080), (4000, 1200), (160, 120))]
    );
}

#[test]
fn the_origin_is_the_top_left_corner_of_all_outputs() {
    assert_eq!(origin(&[hd(-1920, 100), hd(0, -40)]), (-1920, -40));
    assert_eq!(origin(&[hd(300, 200)]), (300, 200));
    assert_eq!(origin(&[]), (0, 0));
}
