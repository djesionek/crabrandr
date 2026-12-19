use super::*;
use crate::model::ScaleFactor;

const DOCKED: &str = include_str!("../../tests/fixtures/arandr/docked.sh");
const MESSY: &str = include_str!("../../tests/fixtures/arandr/messy.sh");

fn connector(name: &str) -> ConnectorName {
    ConnectorName::new(name)
}

fn settings(script: &ImportedScript, name: &str) -> OutputSettings {
    *script.layout.outputs[&connector(name)]
        .settings()
        .unwrap_or_else(|| panic!("{name} is not enabled"))
}

fn warning_lines(script: &ImportedScript) -> Vec<usize> {
    script.warnings.iter().map(|w| w.line).collect()
}

#[test]
fn reads_every_option_from_a_continued_quoted_script() {
    let script = parse_script(DOCKED);
    assert_eq!(script.warnings, vec![]);
    assert_eq!(script.layout.outputs.len(), 4);

    let panel = settings(&script, "eDP-1");
    assert_eq!(
        panel.mode,
        RequestedMode {
            width: 1920,
            height: 1080,
            refresh: None,
            interlaced: false
        }
    );
    assert_eq!(panel.position, Position { x: 0, y: 1440 });
    assert!(!panel.primary);

    let main = settings(&script, "DP-1");
    assert!(main.primary);
    assert_eq!(main.mode.refresh, RefreshRate::from_hz(59.95).ok());
    assert_eq!(main.position, Position { x: 1920, y: 0 });

    let side = settings(&script, "HDMI-1");
    assert_eq!(side.rotation, Rotation::Left);
    assert_eq!(side.reflection, Reflection::X);
    assert_eq!(side.scale, Scale::uniform(1.5).unwrap());
    assert_eq!((side.mode.width, side.mode.height), (1080, 1920));

    assert_eq!(
        script.layout.outputs[&connector("DP-2")],
        OutputConfig::Disabled
    );
}

#[test]
fn a_missing_rate_stays_missing() {
    let script = parse_script("xrandr --output DP-1 --mode 1920x1080 --pos 0x0\n");
    assert_eq!(settings(&script, "DP-1").mode.refresh, None);
}

#[test]
fn rate_may_come_before_mode() {
    let script = parse_script("xrandr --output DP-1 --rate 144 --mode 1920x1080i\n");
    let mode = settings(&script, "DP-1").mode;
    assert_eq!(mode.refresh, RefreshRate::from_millihertz(144_000));
    assert!(mode.interlaced);
}

#[test]
fn defaults_apply_to_unmentioned_options() {
    let script = parse_script("xrandr --output DP-1 --mode 1920x1080\n");
    let s = settings(&script, "DP-1");
    assert_eq!(s.position, Position::default());
    assert_eq!(s.rotation, Rotation::Normal);
    assert_eq!(s.reflection, Reflection::Normal);
    assert_eq!(s.scale, Scale::ONE);
    assert!(!s.primary);
}

#[test]
fn reads_each_rotation_reflection_and_negative_position() {
    let script = parse_script(
        "xrandr --output A --mode 1x1 --rotate right --reflect y --pos -10x-20 \\\n\
         --output B --mode 1x1 --rotate inverted --reflect xy --scale 2x0.5\n",
    );
    let a = settings(&script, "A");
    assert_eq!(a.rotation, Rotation::Right);
    assert_eq!(a.reflection, Reflection::Y);
    assert_eq!(a.position, Position { x: -10, y: -20 });
    let b = settings(&script, "B");
    assert_eq!(b.rotation, Rotation::Inverted);
    assert_eq!(b.reflection, Reflection::Xy);
    assert_eq!(
        b.scale,
        Scale {
            x: ScaleFactor::from_f64(2.0).unwrap(),
            y: ScaleFactor::from_f64(0.5).unwrap()
        }
    );
    assert_eq!(script.warnings, vec![]);
}

#[test]
fn off_wins_over_other_options_and_a_later_call_replaces_an_earlier_one() {
    let script = parse_script(
        "xrandr --output A --mode 1920x1080 --pos 0x0\n\
         xrandr --output A --off && xrandr --output B --mode 800x600 --off\n\
         xrandr --output B --mode 640x480\n",
    );
    assert_eq!(
        script.layout.outputs[&connector("A")],
        OutputConfig::Disabled
    );
    assert_eq!(settings(&script, "B").mode.width, 640);
}

#[test]
fn only_the_last_primary_stays_primary() {
    let script =
        parse_script("xrandr --output A --mode 1x1 --primary --output B --mode 1x1 --primary\n");
    assert!(!settings(&script, "A").primary);
    assert!(settings(&script, "B").primary);
}

#[test]
fn accepts_a_path_to_xrandr_and_a_comment_after_the_command() {
    let script = parse_script("/usr/bin/xrandr --output A --mode 1x1 # keep this\n");
    assert_eq!(script.warnings, vec![]);
    assert!(script.layout.outputs.contains_key(&connector("A")));
}

#[test]
fn quotes_and_escapes_form_one_word() {
    let script = parse_script("xrandr --output 'My\\ Out' --mode \"1920\"x\"1080\"\n");
    assert!(script.layout.outputs.contains_key(&connector("My\\ Out")));
    let script = parse_script("xrandr --output My\\ Out --mode 1x1\n");
    assert!(script.layout.outputs.contains_key(&connector("My Out")));
}

#[test]
fn crlf_scripts_work() {
    let script = parse_script("#!/bin/sh\r\nxrandr --output A --mode 1x1 \\\r\n --off\r\n");
    assert_eq!(script.warnings, vec![]);
    assert_eq!(
        script.layout.outputs[&connector("A")],
        OutputConfig::Disabled
    );
}

#[test]
fn uninterpretable_lines_become_warnings_with_line_numbers() {
    let script = parse_script(MESSY);
    let got: Vec<(usize, &str)> = script
        .warnings
        .iter()
        .map(|w| (w.line, w.message.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![
            (2, "not an xrandr command: sleep"),
            (3, "unsupported xrandr option --gamma ignored"),
            (3, "cannot interpret --rotate sideways"),
            (
                4,
                "--auto needs the live screen to pick a mode; output HDMI-1 is skipped"
            ),
            (4, "unsupported xrandr option --frobnicate ignored"),
            (5, "cannot interpret --rate fast"),
            (5, "cannot interpret --scale 0x2"),
            (
                6,
                "unterminated \" quote; the rest of the script is part of one word"
            ),
            (6, "not an xrandr command: echo"),
        ]
    );
    // What could be read is still returned.
    assert_eq!(settings(&script, "DP-1").mode.width, 1920);
    assert_eq!(settings(&script, "DP-2").mode.refresh, None);
    assert!(!script.layout.outputs.contains_key(&connector("HDMI-1")));
}

#[test]
fn warning_line_follows_continuations() {
    let script = parse_script("xrandr --output A --mode 1x1 \\\n  --bogus \\\n  --off\n");
    assert_eq!(warning_lines(&script), vec![2]);
}

#[test]
fn option_without_value_or_output_is_reported() {
    let script = parse_script("xrandr --mode 1x1 --output\nxrandr --output A --pos\n");
    assert_eq!(warning_lines(&script), vec![1, 1, 2, 2]);
    assert!(script.layout.outputs.is_empty());
}

#[test]
fn comments_blank_lines_and_shebang_are_not_warnings() {
    let script = parse_script("#!/bin/sh\n\n# nothing here\n");
    assert_eq!(script, ImportedScript::default());
}

#[test]
fn a_later_skipped_output_removes_the_earlier_entry() {
    for later in ["--auto", "--preferred", "--pos 1x1", "--mode bogus"] {
        let script = parse_script(&format!(
            "xrandr --output A --mode 800x600 --pos 5x5 --output A {later}\n"
        ));
        assert!(
            !script.layout.outputs.contains_key(&connector("A")),
            "{later}"
        );
        assert_eq!(script.warnings.len(), 1, "{later}: {:?}", script.warnings);
    }
}

#[test]
fn auto_gives_one_warning() {
    let script = parse_script("xrandr --output A --auto\n");
    assert_eq!(script.warnings.len(), 1);
    assert!(script.warnings[0].message.contains("live screen"));
}

#[test]
fn an_unterminated_quote_adds_no_missing_mode_warning() {
    let script = parse_script("xrandr --output A --mode \"1920x1080 --pos 0x0\n");
    assert_eq!(script.warnings.len(), 1, "{:?}", script.warnings);
    assert!(script.warnings[0].message.contains("unterminated"));
}

#[test]
fn problems_before_an_unterminated_quote_are_still_reported() {
    let script = parse_script(
        "xrandr --bogus 1 --output A --mode 1920x1080 --pos zz --rotate sideways \
         --output C --mode \"1280x7\n",
    );
    let got: Vec<&str> = script.warnings.iter().map(|w| w.message.as_str()).collect();
    assert_eq!(
        got,
        vec![
            "unterminated \" quote; the rest of the script is part of one word",
            "unsupported xrandr option --bogus ignored",
            "cannot interpret --pos zz",
            "cannot interpret --rotate sideways",
        ]
    );
    assert_eq!(settings(&script, "A").mode.width, 1920);
    assert!(!script.layout.outputs.contains_key(&connector("C")));
}

#[test]
fn a_quote_that_is_not_an_option_value_keeps_the_missing_mode_warning() {
    for text in [
        "xrandr --output A --output \"B\n",
        "xrandr --output A --mode 1x1 --output B \"x\n",
    ] {
        let script = parse_script(text);
        let got: Vec<&str> = script.warnings.iter().map(|w| w.message.as_str()).collect();
        let missing = if text.contains("--mode") { "B" } else { "A" };
        assert_eq!(got.len(), 2, "{text}: {got:?}");
        assert!(got[0].contains("unterminated"), "{got:?}");
        assert!(
            got[1].contains(&format!("output {missing} has no --mode")),
            "{got:?}"
        );
    }
}

#[test]
fn a_quote_as_an_option_value_silences_only_that_outputs_missing_mode() {
    let script = parse_script("xrandr --output A --output B --mode \"1x\n");
    let got: Vec<&str> = script.warnings.iter().map(|w| w.message.as_str()).collect();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].contains("unterminated"));
    assert!(got[1].contains("output A has no --mode"));
}

mod emit {
    use super::*;

    const PLAIN: &str = "xrandr --output DP-1 --mode 1920x1080 --pos 0x0 --rotate normal\n";

    fn emitted(script: &str) -> String {
        emit_script(&parse_script(script).layout)
    }

    #[test]
    fn writes_the_shape_arandr_writes() {
        assert_eq!(
            emitted(DOCKED),
            "#!/bin/sh\n\
             xrandr --output DP-1 --primary --mode 2560x1440 --rate 59.95 --pos 1920x0 --rotate normal \\\n \
             --output DP-2 --off \\\n \
             --output HDMI-1 --mode 1080x1920 --pos 4480x0 --rotate left --reflect x --scale 1.5x1.5 \\\n \
             --output eDP-1 --mode 1920x1080 --pos 0x1440 --rotate normal\n"
        );
    }

    #[test]
    fn defaults_and_a_missing_rate_are_left_out() {
        let text = emitted(PLAIN);
        assert_eq!(text, format!("#!/bin/sh\n{PLAIN}"));
        assert!(!text.contains("--rate") && !text.contains("--scale"));
        assert!(!text.contains("--reflect") && !text.contains("--primary"));
    }

    #[test]
    fn quotes_connector_names_that_need_it() {
        let script = "xrandr --output 'my out' --off --output \"it's\" --off --output '' --off\n";
        let text = emitted(script);
        assert!(text.contains("--output 'my out' --off"));
        assert!(text.contains(r"--output 'it'\''s' --off"));
        assert!(text.contains("--output '' --off"));
        assert_eq!(parse_script(&text).layout, parse_script(script).layout);
    }

    #[test]
    fn an_empty_layout_is_just_the_shebang() {
        assert_eq!(emit_script(&ResolvedLayout::default()), "#!/bin/sh\n");
    }

    #[test]
    fn rates_are_written_exactly() {
        for (mhz, text) in [
            (60_000, "60"),
            (59_950, "59.95"),
            (59_951, "59.951"),
            (1, "0.001"),
        ] {
            let mut layout = parse_script(PLAIN).layout;
            let Some(OutputConfig::Enabled(settings)) = layout.outputs.values_mut().next() else {
                unreachable!("PLAIN has one enabled output");
            };
            settings.mode.refresh = RefreshRate::from_millihertz(mhz);
            let emitted = emit_script(&layout);
            assert!(emitted.contains(&format!(" --rate {text} ")), "{emitted}");
        }
    }

    #[test]
    fn every_fixture_round_trips() {
        for fixture in [DOCKED, MESSY] {
            let first = parse_script(fixture).layout;
            let again = parse_script(&emit_script(&first));
            assert_eq!(again.warnings, vec![]);
            assert_eq!(again.layout, first);
        }
    }

    /// A small deterministic generator, so the test needs no extra crate.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self, below: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % below
        }

        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[self.next(items.len() as u64) as usize]
        }
    }

    fn generated(rng: &mut Rng) -> ResolvedLayout {
        const NAMES: [&str; 8] = [
            "eDP-1",
            "DP-1",
            "HDMI-A-1",
            "DVI-I-1-1",
            "my out",
            "it's",
            "a$b",
            "x;y #z",
        ];
        const SCALES: [f64; 5] = [0.5, 1.0, 1.5, 1.0 / 3.0, 2.000015];
        let mut layout = ResolvedLayout::default();
        let mut primary_given = false;
        for _ in 0..rng.next(6) + 1 {
            let name = ConnectorName::new(format!(
                "{}{}",
                rng.pick(&NAMES),
                if rng.next(2) == 0 { "" } else { "-2" }
            ));
            let config = if rng.next(4) == 0 {
                OutputConfig::Disabled
            } else {
                let primary = !primary_given && rng.next(3) == 0;
                primary_given |= primary;
                OutputConfig::Enabled(OutputSettings {
                    mode: RequestedMode {
                        width: 1 + rng.next(8000) as u32,
                        height: 1 + rng.next(5000) as u32,
                        refresh: (rng.next(2) == 0)
                            .then(|| RefreshRate::from_millihertz(1 + rng.next(400_000) as u32))
                            .flatten(),
                        interlaced: rng.next(2) == 0,
                    },
                    position: Position {
                        x: rng.next(20_000) as i32 - 5_000,
                        y: rng.next(20_000) as i32 - 5_000,
                    },
                    rotation: rng.pick(&[
                        Rotation::Normal,
                        Rotation::Left,
                        Rotation::Right,
                        Rotation::Inverted,
                    ]),
                    reflection: rng.pick(&[
                        Reflection::Normal,
                        Reflection::X,
                        Reflection::Y,
                        Reflection::Xy,
                    ]),
                    scale: Scale::new(rng.pick(&SCALES), rng.pick(&SCALES)).unwrap(),
                    primary,
                })
            };
            layout.outputs.insert(name, config);
        }
        // A replaced output may have held the only primary; that is fine for the property.
        layout
    }

    #[test]
    fn generated_layouts_round_trip() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut seen = [false; 6];
        for _ in 0..2000 {
            let layout = generated(&mut rng);
            for config in layout.outputs.values() {
                if let OutputConfig::Enabled(s) = config {
                    seen[0] |= s.primary;
                    seen[1] |= s.mode.interlaced;
                    seen[2] |= s.mode.refresh.is_some();
                    seen[3] |= s.rotation != Rotation::Normal;
                    seen[4] |= s.reflection != Reflection::Normal;
                    seen[5] |= s.scale != Scale::ONE;
                }
            }
            let text = emit_script(&layout);
            let back = parse_script(&text);
            assert_eq!(back.warnings, vec![], "{text}");
            assert_eq!(back.layout, layout, "{text}");
        }
        assert_eq!(seen, [true; 6], "the generator must cover every option");
    }
}
