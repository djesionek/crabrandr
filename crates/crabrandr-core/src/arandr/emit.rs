//! Writes a layout as an ARandR-style shell script (R-MIG-2).

use std::fmt::Write;

use crate::model::{
    OutputConfig, OutputSettings, Reflection, RefreshRate, ResolvedLayout, Rotation, Scale,
    ScaleFactor,
};

/// Writes `layout` as a script ARandR can open: a `/bin/sh` shebang and one `xrandr` call
/// with one `--output` group per output, in connector order. Disabled outputs are `--off`.
///
/// Per enabled output: `--primary` if set, `--mode`, `--rate` only when the layout names a
/// refresh rate, `--pos`, `--rotate` (always, as ARandR writes it), and `--reflect` and
/// `--scale` only when they are not the default. Connector names are shell-quoted when
/// they need it. A layout without outputs gives the shebang alone.
///
/// [`parse_script`](super::parse_script) reads the result back into the same layout,
/// provided at most one output is primary (a script cannot say more).
pub fn emit_script(layout: &ResolvedLayout) -> String {
    let mut out = String::from("#!/bin/sh\n");
    for (n, (name, config)) in layout.outputs.iter().enumerate() {
        out.push_str(if n == 0 { "xrandr" } else { " \\\n" });
        let _ = write!(out, " --output {}", quote(name.as_str()));
        match config {
            OutputConfig::Disabled => out.push_str(" --off"),
            OutputConfig::Enabled(settings) => push_settings(&mut out, settings),
        }
    }
    if !layout.outputs.is_empty() {
        out.push('\n');
    }
    out
}

fn push_settings(out: &mut String, s: &OutputSettings) {
    if s.primary {
        out.push_str(" --primary");
    }
    let _ = write!(
        out,
        " --mode {}x{}{}",
        s.mode.width,
        s.mode.height,
        if s.mode.interlaced { "i" } else { "" }
    );
    if let Some(rate) = s.mode.refresh {
        let _ = write!(out, " --rate {}", hertz(rate));
    }
    let _ = write!(out, " --pos {}x{}", s.position.x, s.position.y);
    let rotate = match s.rotation {
        Rotation::Normal => "normal",
        Rotation::Left => "left",
        Rotation::Right => "right",
        Rotation::Inverted => "inverted",
    };
    let _ = write!(out, " --rotate {rotate}");
    let reflect = match s.reflection {
        Reflection::Normal => None,
        Reflection::X => Some("x"),
        Reflection::Y => Some("y"),
        Reflection::Xy => Some("xy"),
    };
    if let Some(reflect) = reflect {
        let _ = write!(out, " --reflect {reflect}");
    }
    if s.scale != Scale::ONE {
        let _ = write!(
            out,
            " --scale {}x{}",
            decimal(s.scale.x),
            decimal(s.scale.y)
        );
    }
}

/// Hertz with up to three decimals, without trailing zeros; exact, no float involved.
fn hertz(rate: RefreshRate) -> String {
    let millihertz = rate.millihertz();
    let (whole, frac) = (millihertz / 1000, millihertz % 1000);
    if frac == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{frac:03}")
            .trim_end_matches('0')
            .to_string()
    }
}

/// The shortest decimal that reads back to the same factor.
fn decimal(factor: ScaleFactor) -> String {
    factor.to_short_decimal().to_string()
}

/// `name` as one shell word: unchanged if it holds only characters that are never special,
/// otherwise in single quotes.
fn quote(name: &str) -> String {
    let plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.,:+@%/=-".contains(c));
    if plain {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', r"'\''"))
    }
}
