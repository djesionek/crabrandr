//! Reads the `xrandr` call in an ARandR script into a layout (R-MIG-1) and writes a layout
//! back as such a script (R-MIG-2, see [`emit_script`]).
//!
//! A script names connectors, not monitors, so the result is a [`ResolvedLayout`] keyed by
//! connector name. Binding it to a setup is a later step (R-MIG-3).
//!
//! Understood per output: `--mode`, `--pos`, `--rotate`, `--primary`, `--off`, `--rate`,
//! `--scale` and `--reflect`. Shell quoting (single, double, backslash), line continuations,
//! comments and `;`/`&&`/newline command separators are handled. Anything else is returned
//! as an [`ImportWarning`] with its line number instead of being dropped silently.
//!
//! An unterminated quote swallows the rest of the script into one word. That word is not
//! interpreted, and the warnings it would cause (a missing value, or a missing mode for the
//! output whose option it was the value of) are replaced by the one unterminated-quote warning. Options before it
//! are interpreted and warned about as usual.
//!
//! Rules where `xrandr` itself would use the current state of the screen, which a script
//! alone does not know:
//!
//! - no `--pos`: the output is placed at `0x0`;
//! - no `--mode` (or `--auto`): the output cannot be represented and is skipped, with a
//!   warning;
//! - no `--rate`: the refresh rate stays unset ([`RequestedMode::refresh`] is `None`);
//! - a later `--output` for the same connector replaces the earlier one;
//! - `--primary` on an output clears it on all others.

mod emit;
mod shell;

use std::collections::BTreeMap;

use crate::model::{
    ConnectorName, OutputConfig, OutputSettings, Position, Reflection, RefreshRate, RequestedMode,
    ResolvedLayout, Rotation, Scale,
};

pub use emit::emit_script;
use shell::{Command, split_commands};

/// Something in the script that was not understood. Nothing is dropped without one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportWarning {
    /// 1-based line of the script the problem starts on.
    pub line: usize,
    pub message: String,
}

/// The result of reading a script.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportedScript {
    pub layout: ResolvedLayout,
    pub warnings: Vec<ImportWarning>,
}

/// Parses the text of an ARandR (shell) script. Never fails: problems become warnings.
pub fn parse_script(text: &str) -> ImportedScript {
    let (commands, mut warnings) = split_commands(text);
    let mut outputs = BTreeMap::new();
    for command in &commands {
        let is_xrandr = command
            .words
            .first()
            .is_some_and(|w| w.text.rsplit('/').next() == Some("xrandr"));
        if is_xrandr {
            parse_xrandr(command, &mut outputs, &mut warnings);
        } else {
            let first = &command.words[0];
            warnings.push(ImportWarning {
                line: first.line,
                message: format!("not an xrandr command: {}", first.text),
            });
        }
    }
    warnings.sort_by_key(|w| w.line);
    ImportedScript {
        layout: ResolvedLayout { outputs },
        warnings,
    }
}

/// The options given for one `--output`, before they are combined.
struct Pending {
    name: ConnectorName,
    line: usize,
    off: bool,
    mode: Option<(u32, u32, bool)>,
    mode_given: bool,
    rate: Option<RefreshRate>,
    position: Position,
    rotation: Rotation,
    reflection: Reflection,
    scale: Scale,
    primary: bool,
}

impl Pending {
    fn new(name: &str, line: usize) -> Self {
        Self {
            name: ConnectorName::new(name),
            line,
            off: false,
            mode: None,
            mode_given: false,
            rate: None,
            position: Position::default(),
            rotation: Rotation::Normal,
            reflection: Reflection::Normal,
            scale: Scale::ONE,
            primary: false,
        }
    }

    fn finish(
        self,
        outputs: &mut BTreeMap<ConnectorName, OutputConfig>,
        warnings: &mut Vec<ImportWarning>,
        quiet: bool,
    ) {
        let config = if self.off {
            OutputConfig::Disabled
        } else if let Some((width, height, interlaced)) = self.mode {
            if self.primary {
                for config in outputs.values_mut() {
                    if let OutputConfig::Enabled(settings) = config {
                        settings.primary = false;
                    }
                }
            }
            OutputConfig::Enabled(OutputSettings {
                mode: RequestedMode {
                    width,
                    height,
                    refresh: self.rate,
                    interlaced,
                },
                position: self.position,
                rotation: self.rotation,
                reflection: self.reflection,
                scale: self.scale,
                primary: self.primary,
            })
        } else {
            // A skipped output also replaces whatever an earlier call set for it.
            outputs.remove(&self.name);
            if !self.mode_given && !quiet {
                warnings.push(ImportWarning {
                    line: self.line,
                    message: format!(
                        "output {} has no --mode, so it is skipped; xrandr would pick a mode \
                         from the live screen",
                        self.name
                    ),
                });
            }
            return;
        };
        outputs.insert(self.name, config);
    }
}

fn parse_xrandr(
    command: &Command,
    outputs: &mut BTreeMap<ConnectorName, OutputConfig>,
    warnings: &mut Vec<ImportWarning>,
) {
    // An unterminated quote makes the last word swallow the rest of the script. That word is
    // not interpreted, and the problems it causes (a missing value, or a missing mode for the
    // output whose option it was the value of) are not reported: the unterminated-quote
    // warning covers them.
    let cut = command.truncated;
    let end = command.words.len() - usize::from(cut);
    let words = command.words.get(1..end).unwrap_or(&[]);
    let mut current: Option<Pending> = None;
    let mut warn = |line: usize, message: String| warnings.push(ImportWarning { line, message });
    let mut finished: Vec<Pending> = Vec::new();
    // The unterminated word was the value of an option of the output being read.
    let mut holds_quote = false;

    let mut i = 0;
    while i < words.len() {
        let option = &words[i];
        i += 1;
        // The value of an option is the next word unless that is another long option.
        let value = |i: &mut usize| match words.get(*i) {
            Some(w) if !w.text.starts_with("--") => {
                *i += 1;
                Some(w.text.as_str())
            }
            _ => None,
        };
        let name = option.text.as_str();
        let line = option.line;

        if name == "--output" {
            if let Some(done) = current.take() {
                finished.push(done);
            }
            match value(&mut i) {
                Some(connector) => current = Some(Pending::new(connector, line)),
                None if cut && i >= words.len() => {}
                None => warn(line, "--output without a connector name".into()),
            }
            continue;
        }

        let per_output = matches!(
            name,
            "--mode"
                | "--pos"
                | "--rotate"
                | "--rate"
                | "--scale"
                | "--reflect"
                | "--primary"
                | "--off"
                | "--auto"
                | "--preferred"
        );
        if !per_output {
            while value(&mut i).is_some() {}
            warn(line, format!("unsupported xrandr option {name} ignored"));
            continue;
        }
        let Some(pending) = current.as_mut() else {
            while value(&mut i).is_some() {}
            warn(line, format!("{name} before any --output ignored"));
            continue;
        };

        match name {
            "--primary" => pending.primary = true,
            "--off" => pending.off = true,
            "--auto" | "--preferred" => {
                pending.mode = None;
                pending.mode_given = true;
                warn(
                    line,
                    format!(
                        "{name} needs the live screen to pick a mode; output {} is skipped",
                        pending.name
                    ),
                );
            }
            _ => {
                let Some(text) = value(&mut i) else {
                    if cut && i >= words.len() {
                        // The broken word was this option's value.
                        holds_quote = true;
                    } else {
                        warn(line, format!("{name} without a value"));
                    }
                    pending.mode_given |= name == "--mode";
                    continue;
                };
                let ok = match name {
                    "--mode" => {
                        pending.mode_given = true;
                        parse_mode(text).map(|m| pending.mode = Some(m)).is_some()
                    }
                    "--pos" => parse_pair::<i32>(text)
                        .map(|(x, y)| pending.position = Position { x, y })
                        .is_some(),
                    "--rotate" => parse_rotation(text).map(|r| pending.rotation = r).is_some(),
                    "--reflect" => parse_reflection(text)
                        .map(|r| pending.reflection = r)
                        .is_some(),
                    "--rate" => text
                        .parse::<f64>()
                        .ok()
                        .and_then(|hz| RefreshRate::from_hz(hz).ok())
                        .map(|r| pending.rate = Some(r))
                        .is_some(),
                    "--scale" => parse_scale(text).map(|s| pending.scale = s).is_some(),
                    _ => unreachable!("per-output option list is closed"),
                };
                if !ok {
                    warn(line, format!("cannot interpret {name} {text}"));
                }
            }
        }
    }
    finished.extend(current);
    let last = finished.len().saturating_sub(1);
    for (n, pending) in finished.into_iter().enumerate() {
        pending.finish(outputs, warnings, holds_quote && n == last);
    }
}

/// `WxH`, optionally followed by `i` for an interlaced mode.
fn parse_mode(text: &str) -> Option<(u32, u32, bool)> {
    let (text, interlaced) = match text.strip_suffix('i') {
        Some(rest) => (rest, true),
        None => (text, false),
    };
    let (w, h) = parse_pair::<u32>(text)?;
    (w > 0 && h > 0).then_some((w, h, interlaced))
}

/// `AxB`, where `x` separates two numbers (the first may carry a minus sign).
fn parse_pair<T: std::str::FromStr>(text: &str) -> Option<(T, T)> {
    let split = text.char_indices().skip(1).find(|&(_, c)| c == 'x')?.0;
    Some((text[..split].parse().ok()?, text[split + 1..].parse().ok()?))
}

fn parse_rotation(text: &str) -> Option<Rotation> {
    Some(match text {
        "normal" => Rotation::Normal,
        "left" => Rotation::Left,
        "right" => Rotation::Right,
        "inverted" => Rotation::Inverted,
        _ => return None,
    })
}

fn parse_reflection(text: &str) -> Option<Reflection> {
    Some(match text {
        "normal" => Reflection::Normal,
        "x" => Reflection::X,
        "y" => Reflection::Y,
        "xy" => Reflection::Xy,
        _ => return None,
    })
}

/// `XxY`, or one number for both axes.
fn parse_scale(text: &str) -> Option<Scale> {
    let (x, y) = match parse_pair::<f64>(text) {
        Some(pair) => pair,
        None => {
            let both = text.parse().ok()?;
            (both, both)
        }
    };
    Scale::new(x, y).ok()
}

#[cfg(test)]
mod tests;
