use super::*;

/// Every letter half as wide as the text size.
fn measure(line: &Line) -> f32 {
    line.text.chars().count() as f32 * line.size / 2.0
}

fn texts(content: &str, size: (f32, f32)) -> Vec<String> {
    fit(content, size, measure)
        .into_iter()
        .map(|line| line.text)
        .collect()
}

const ROTATED: &str = "DP-1\n2560x1440 as 1440x2560";

#[test]
fn a_line_breaks_then_shortens_then_goes_as_the_box_narrows() {
    // At a height of 200 the names are 17 and the rest 14: 7 a letter below the names.
    let at = |width| texts(ROTATED, (width, 200.0));
    assert_eq!(at(169.0), ["DP-1", "2560x1440 as 1440x2560"]);
    assert_eq!(at(161.0), ["DP-1", "2560x1440", "as 1440x2560"]);
    assert_eq!(at(92.0), ["DP-1", "2560x1440", "as 1440x2560"]);
    assert_eq!(at(91.0), ["DP-1", "1440x2560"]);
    assert_eq!(at(71.0), ["DP-1", "1440x2560"]);
    // The same again at the smallest size before a line is left out: 5 a letter.
    assert_eq!(at(70.0), ["DP-1", "2560x1440", "as 1440x2560"]);
    assert_eq!(at(67.0), ["DP-1", "1440x2560"]);
    assert_eq!(at(53.0), ["DP-1", "1440x2560"]);
    assert_eq!(at(52.0), ["DP-1"]);
    assert_eq!(at(42.0), ["DP-1"]);
    assert_eq!(fit(ROTATED, (41.0, 200.0), measure)[0].size, 14.0);
    assert!(at(27.0).is_empty());
}

#[test]
fn the_name_goes_last() {
    // Too narrow for the name, wide enough for the size: nothing, rather than a box that
    // does not say which output it is.
    assert!(texts("HDMI-A-1234567\n800x600", (60.0, 200.0)).is_empty());
    assert_eq!(
        texts("DisplayPort-1\n800x600", (80.0, 200.0))[0],
        "DisplayPort-1"
    );
    // Too low for two lines: the name stays.
    assert_eq!(texts(ROTATED, (300.0, 30.0)), ["DP-1"]);
    assert!(texts(ROTATED, (300.0, 15.0)).is_empty());
}

#[test]
fn a_low_box_takes_lower_forms_before_it_leaves_lines_out() {
    let marked = format!("{ROTATED}{}", super::super::CARRIED_MARK);
    // Narrow enough to break both lines, and high enough for all of it.
    assert_eq!(
        texts(&marked, (100.0, 200.0)),
        [
            "DP-1",
            "2560x1440",
            "as 1440x2560",
            "edits kept,",
            "not applied"
        ]
    );
    assert_eq!(
        texts(&marked, (100.0, 60.0)),
        ["DP-1", "1440x2560", "not applied"]
    );
    assert_eq!(texts(&marked, (100.0, 45.0)), ["DP-1", "1440x2560"]);
}

#[test]
fn the_mark_of_kept_edits_says_less_in_a_narrow_box() {
    let marked = format!("DP-1\n800x600{}", super::super::CARRIED_MARK);
    let last = |width| texts(&marked, (width, 200.0)).pop().unwrap();
    assert_eq!(last(200.0), "edits kept, not applied");
    assert_eq!(last(100.0), "not applied");
    assert_eq!(texts(&marked, (100.0, 200.0))[2], "edits kept,");
    assert_eq!(last(60.0), "800x600");
}

#[test]
fn mirrored_outputs_break_their_names_and_say_a_shared_size_once() {
    let mirrored = "eDP-1, DP-1\n1920x1080 as 1080x1920\n3840x2160 as 1080x1920";
    assert_eq!(
        texts(mirrored, (80.0, 300.0)),
        ["eDP-1,", "DP-1", "1080x1920"]
    );
}

#[test]
fn no_box_is_too_small_or_too_large() {
    let marked = format!(
        "eDP-1, DisplayPort-1\n2560x1440 as 1440x2560\n1920x1080{}",
        super::super::CARRIED_MARK
    );
    for width in 0..300 {
        for height in (0..300).step_by(3) {
            let lines = fit(&marked, (width as f32, height as f32), measure);
            let room = |length: i32| length as f32 - 2.0 * PADDING;
            assert!(lines.is_empty() || super::height(&lines) <= room(height));
            assert!(lines.iter().all(|line| measure(line) <= room(width)));
            assert!(lines.first().is_none_or(|line| line.name));
            let name = lines.first().map_or(0.0, |line| line.size);
            assert!(lines.iter().all(|line| line.name || line.size <= name));
        }
    }
}

#[test]
fn the_name_shrinks_by_steps_and_no_line_is_larger_than_it() {
    let sizes = |width| -> Vec<f32> {
        fit("DisplayPort-1\n800x600", (width, 200.0), measure)
            .iter()
            .map(|line| line.size)
            .collect()
    };
    // 13 letters: 110.5 wide at 17, 91 at 14, 78 at 12 and 65 at 10.
    assert_eq!(sizes(130.0), [17.0, 14.0]);
    assert_eq!(sizes(110.0), [14.0, 14.0]);
    assert_eq!(sizes(90.0), [12.0, 12.0]);
    assert_eq!(sizes(75.0), [10.0, 10.0]);
}

#[test]
fn a_name_of_two_words_breaks_before_it_is_left_out() {
    let label = "DisplayPort-1\n800x600";
    assert_eq!(texts(label, (73.0, 200.0))[0], "DisplayPort-1");
    assert_eq!(
        texts(label, (72.0, 200.0)),
        ["Display", "Port-1", "800x600"]
    );
    assert!(texts(label, (42.0, 200.0)).is_empty());
    // `eDP-1` is one word.
    assert!(texts("eDP-1", (32.0, 200.0)).is_empty());
}

#[test]
fn mirrored_names_of_two_words_break_one_by_one() {
    // At 60 of room "eDP-1," is whole and "DisplayPort-1" is not.
    let at = |content| texts(content, (68.0, 300.0));
    assert_eq!(
        at("eDP-1, DisplayPort-1\n800x600"),
        ["eDP-1,", "Display", "Port-1", "800x600"]
    );
    // A name that another follows keeps its comma.
    assert_eq!(
        at("DisplayPort-1, eDP-1\n800x600"),
        ["Display", "Port-1,", "eDP-1", "800x600"]
    );
    // A word the two share is written for each.
    assert_eq!(
        at("DisplayPort-1, DisplayPort-2\n800x600"),
        ["Display", "Port-1,", "Display", "Port-2", "800x600"]
    );
}
