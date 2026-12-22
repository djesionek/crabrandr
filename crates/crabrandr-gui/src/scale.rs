//! The scale of everything crabrandr draws (R-GUI-7): the editor, the chooser and the tray
//! menu.
//!
//! The toolkit would pick a scale of its own: winit reads `Xft.dpi` (through XSETTINGS
//! first), and without it computes one from the millimetres RandR reports for the output
//! the window is on, which are often wrong for a laptop panel and follow every layout
//! change. Here the choice is made in one place, by [`choose`], from what the user said and
//! `Xft.dpi`, never from millimetres, and the toolkit's own scale is pinned to 1
//! ([`needs_pinning`]), so that the two do not multiply.

use std::{
    ffi::{OsStr, OsString},
    os::unix::process::CommandExt,
    process::Command,
};

use crabrandr_core::config::GUI_SCALE_RANGE;
use x11rb::{
    connection::Connection,
    protocol::xproto::{AtomEnum, ConnectionExt},
    rust_connection::RustConnection,
};

/// The environment variable with which winit takes a scale factor instead of its own.
const WINIT_SCALE: &str = "WINIT_X11_SCALE_FACTOR";

/// The DPI at which the scale is 1.
const BASE_DPI: f64 = 96.0;

/// The scale: the command line over the configuration over `Xft.dpi`, else 1. Whatever the
/// source, the result is within `GUI_SCALE_RANGE`; a value that is not a usable number
/// (`NaN`, zero, negative) counts as not given.
pub fn choose(cli: Option<f64>, config: Option<f64>, xft_dpi: Option<f64>) -> f64 {
    let usable = |value: &f64| value.is_finite() && *value > 0.0;
    cli.filter(usable)
        .or(config.filter(usable))
        .or(xft_dpi.filter(usable).map(|dpi| dpi / BASE_DPI))
        .unwrap_or(1.0)
        .clamp(*GUI_SCALE_RANGE.start(), *GUI_SCALE_RANGE.end())
}

/// The value of `--scale`.
pub fn parse_factor(text: &str) -> Result<f64, String> {
    text.parse::<f64>()
        .ok()
        .filter(|value| GUI_SCALE_RANGE.contains(value))
        .ok_or_else(|| {
            format!(
                "invalid scale {text:?}: expected a number from {} to {}",
                GUI_SCALE_RANGE.start(),
                GUI_SCALE_RANGE.end()
            )
        })
}

/// Takes `--scale <factor>` or `--scale=<factor>` off the front of `args`. The last one
/// wins.
pub fn split_option(args: &[OsString]) -> Result<(Option<f64>, &[OsString]), String> {
    let mut scale = None;
    let mut rest = args;
    loop {
        let value = match rest {
            [flag, value, tail @ ..] if flag == "--scale" => {
                rest = tail;
                value.to_string_lossy().into_owned()
            }
            [flag] if flag == "--scale" => return Err("--scale needs a factor".to_owned()),
            [flag, tail @ ..] if flag.to_string_lossy().starts_with("--scale=") => {
                rest = tail;
                flag.to_string_lossy()["--scale=".len()..].to_owned()
            }
            _ => return Ok((scale, rest)),
        };
        scale = Some(parse_factor(&value)?);
    }
}

/// `Xft.dpi` in the text of the `RESOURCE_MANAGER` property, where `xrdb` puts it and
/// desktops set it for scaled screens.
pub fn xft_dpi(resources: &str) -> Option<f64> {
    resources
        .lines()
        .find_map(|line| line.strip_prefix("Xft.dpi:")?.trim().parse().ok())
}

/// The `RESOURCE_MANAGER` text of the default screen's root window; `None` when the display
/// cannot be reached or has none.
pub fn read_resources() -> Option<String> {
    let (x, screen) = RustConnection::connect(None).ok()?;
    let root = x.setup().roots.get(screen)?.root;
    let reply = x
        .get_property(
            false,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            0,
            1 << 16,
        )
        .ok()?
        .reply()
        .ok()?;
    Some(String::from_utf8_lossy(&reply.value).into_owned())
}

/// The scale to use now: [`choose`] with `Xft.dpi` read from the display.
pub fn current(cli: Option<f64>, config: Option<f64>) -> f64 {
    choose(cli, config, read_resources().as_deref().and_then(xft_dpi))
}

/// Whether winit's own scale is still to be pinned, given its variable: it is when the
/// variable is not 1 already.
pub fn needs_pinning(variable: Option<&OsStr>) -> bool {
    variable != Some(OsStr::new("1"))
}

/// Starts this program again with winit's scale pinned to 1, as the environment cannot be
/// changed from inside the process (no `unsafe`, R-Q-5). Returns only when that failed.
pub fn pin_toolkit_scale() -> Option<std::io::Error> {
    if !needs_pinning(std::env::var_os(WINIT_SCALE).as_deref()) {
        return None;
    }
    let program = match std::env::current_exe() {
        Ok(program) => program,
        Err(error) => return Some(error),
    };
    Some(
        Command::new(program)
            .args(std::env::args_os().skip(1))
            .env(WINIT_SCALE, "1")
            .exec(),
    )
}

#[cfg(test)]
mod tests;
