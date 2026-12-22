use std::ffi::OsString;

use super::*;

fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

#[test]
fn without_a_setting_or_xft_dpi_the_scale_is_one() {
    assert_eq!(choose(None, None, None), 1.0);
}

#[test]
fn xft_dpi_gives_the_scale_by_96() {
    assert_eq!(choose(None, None, Some(96.0)), 1.0);
    assert_eq!(choose(None, None, Some(144.0)), 1.5);
    assert_eq!(choose(None, None, Some(192.0)), 2.0);
}

#[test]
fn the_command_line_beats_the_config_and_the_config_beats_xft_dpi() {
    assert_eq!(choose(Some(2.0), Some(1.25), Some(144.0)), 2.0);
    assert_eq!(choose(None, Some(1.25), Some(144.0)), 1.25);
    assert_eq!(choose(None, None, Some(144.0)), 1.5);
}

#[test]
fn the_scale_stays_within_bounds() {
    assert_eq!(choose(None, None, Some(10.0)), 0.5);
    assert_eq!(choose(None, None, Some(9600.0)), 4.0);
    assert_eq!(choose(Some(9.0), None, None), 4.0);
}

#[test]
fn a_value_that_is_no_scale_counts_as_not_given() {
    assert_eq!(choose(Some(f64::NAN), Some(0.0), Some(-96.0)), 1.0);
    assert_eq!(choose(Some(f64::NAN), Some(1.25), Some(144.0)), 1.25);
    assert_eq!(choose(None, None, Some(f64::INFINITY)), 1.0);
}

#[test]
fn the_dpi_is_read_from_the_resources_and_from_nothing_else() {
    let resources = "Xft.antialias:\t1\nXft.dpi:\t144\nXterm*faceSize: 12\n";
    assert_eq!(xft_dpi(resources), Some(144.0));
    assert_eq!(xft_dpi("Xft.dpi: 110.5\n"), Some(110.5));
    assert_eq!(xft_dpi("Xft.antialias: 1\n"), None);
    assert_eq!(xft_dpi("Xft.dpi: large\n"), None);
    assert_eq!(xft_dpi(""), None);
}

#[test]
fn the_scale_option_is_taken_off_the_front() {
    let given = args(&["--scale", "1.5", "chooser"]);
    assert_eq!(split_option(&given), Ok((Some(1.5), &given[2..])));
    let given = args(&["--scale=2", "tray"]);
    assert_eq!(split_option(&given), Ok((Some(2.0), &given[1..])));
    let given = args(&["--scale=2", "--scale", "1.25"]);
    assert_eq!(split_option(&given), Ok((Some(1.25), &given[3..])));
    let given = args(&["chooser"]);
    assert_eq!(split_option(&given), Ok((None, &given[..])));
    assert_eq!(split_option(&[]), Ok((None, &[][..])));
}

#[test]
fn a_bad_scale_option_is_an_error() {
    for bad in [
        args(&["--scale"]),
        args(&["--scale", "big"]),
        args(&["--scale=0"]),
        args(&["--scale", "4.1"]),
        args(&["--scale=NaN"]),
    ] {
        assert!(split_option(&bad).is_err(), "{bad:?}");
    }
}

#[test]
fn the_toolkit_is_pinned_unless_it_is_pinned_already() {
    assert!(needs_pinning(None));
    assert!(needs_pinning(Some(OsStr::new("2"))));
    assert!(needs_pinning(Some(OsStr::new("randr"))));
    assert!(!needs_pinning(Some(OsStr::new("1"))));
}

#[test]
fn the_last_xft_dpi_line_wins() {
    assert_eq!(xft_dpi("Xft.dpi:\t96\nXft.dpi:\t192\n"), Some(192.0));
    assert_eq!(xft_dpi("Xft.dpi: 120\nXft.antialias: 1\n"), Some(120.0));
    assert_eq!(xft_dpi("Xft.antialias: 1\n"), None);
}

#[test]
fn the_menu_is_drawn_at_96_times_the_scale() {
    assert_eq!(menu_dpi(None, None, "Xft.dpi:\t144\n"), 144.0);
    assert_eq!(menu_dpi(None, None, ""), 96.0);
    assert_eq!(menu_dpi(None, Some(2.0), "Xft.dpi:\t144\n"), 192.0);
    assert_eq!(menu_dpi(Some(1.5), Some(2.0), "Xft.dpi:\t144\n"), 144.0);
}

#[test]
fn the_restart_pins_winit_and_keeps_the_arguments() {
    let command = pinned_command(Some(OsStr::new("randr")), args(&["--scale=2", "tray"]))
        .expect("not pinned yet");
    assert_eq!(command.get_program(), "/proc/self/exe");
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        ["--scale=2", "tray"]
    );
    let pinned: Vec<_> = command
        .get_envs()
        .filter(|(name, _)| *name == "WINIT_X11_SCALE_FACTOR")
        .collect();
    assert_eq!(
        pinned,
        [(OsStr::new("WINIT_X11_SCALE_FACTOR"), Some(OsStr::new("1")))]
    );
    assert!(pinned_command(Some(OsStr::new("1")), args(&[])).is_none());
}

#[test]
fn a_failed_restart_names_proc() {
    let said = pin_failure(&std::io::Error::from(std::io::ErrorKind::NotFound));
    assert!(said.contains("is /proc mounted?"), "{said}");
    assert!(said.contains("entity not found"), "{said}");
}
