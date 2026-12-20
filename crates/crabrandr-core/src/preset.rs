//! Built-in presets: standard layouts generated for the connected monitors (R-CHO-1).
//!
//! [`generate`] is a pure decision from the monitors, what each offers and the lid reading
//! to a [`Layout`]. Nothing here reads a display or applies anything.
//!
//! Rules every preset follows:
//!
//! - Monitors the preset uses are unrotated, unreflected and unscaled, so a mode's size is
//!   the size it takes on screen. A monitor the preset does not use is switched off.
//! - A monitor that offers no mode at all (no preferred mode and an empty mode list) cannot
//!   be lit, so no preset uses it.
//! - A monitor runs its preferred mode. Without one it runs the best mode it lists: not
//!   interlaced, then the largest area, then the widest, then the highest refresh rate. A mode
//!   without a refresh rate ranks below every mode with one.
//! - The internal panel comes first in the order of monitors, then the external monitors in
//!   the order given. A closed lid hides the panel from every preset while an external
//!   monitor can be used (R-X11-5 keeps the panel as the last resort when none can).
//! - The primary output is the first external monitor the preset uses, else the panel.
//! - Positions start at 0,0, so none is negative.

use std::{fmt, str::FromStr};

use crate::{
    lid::{LidReading, LidState},
    model::{
        Layout, Mode, MonitorId, OutputConfig, OutputSettings, Position, RefreshRate, RequestedMode,
    },
};

/// One of the built-in presets (R-CHO-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Preset {
    /// Monitors side by side from left to right: the panel, then the external monitors.
    ExtendRight,
    /// The same order from right to left: the panel is rightmost.
    ExtendLeft,
    /// Monitors stacked, left-aligned: the panel at the bottom, the external monitors above
    /// it, the first one nearest.
    ExtendAbove,
    /// Every monitor at 0,0 in the highest resolution all of them offer.
    Mirror,
    /// Only the external monitors, side by side from left to right.
    ExternalOnly,
    /// Only the internal panel.
    InternalOnly,
}

impl Preset {
    /// All presets, in the order they are listed.
    pub const ALL: [Preset; 6] = [
        Self::ExtendRight,
        Self::ExtendLeft,
        Self::ExtendAbove,
        Self::Mirror,
        Self::ExternalOnly,
        Self::InternalOnly,
    ];

    /// The name the preset is selected by (`crabrandr preset <name>`, `preset:<name>`).
    pub fn name(self) -> &'static str {
        match self {
            Self::ExtendRight => "extend-right",
            Self::ExtendLeft => "extend-left",
            Self::ExtendAbove => "extend-above",
            Self::Mirror => "mirror",
            Self::ExternalOnly => "external-only",
            Self::InternalOnly => "internal-only",
        }
    }
}

impl fmt::Display for Preset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A name that is not one of the presets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownPreset(pub String);

impl fmt::Display for UnknownPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<_> = Preset::ALL.iter().map(|p| p.name()).collect();
        write!(
            f,
            "no preset named `{}`; the presets are {}",
            self.0,
            names.join(", ")
        )
    }
}

impl std::error::Error for UnknownPreset {}

impl FromStr for Preset {
    type Err = UnknownPreset;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|preset| preset.name() == name)
            .ok_or_else(|| UnknownPreset(name.to_owned()))
    }
}

/// A connected monitor as presets see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetMonitor {
    pub monitor: MonitorId,
    /// Whether this is the built-in panel (R-PROF-8).
    pub internal: bool,
    /// Every mode the monitor offers.
    pub modes: Vec<Mode>,
    pub preferred_mode: Option<Mode>,
}

/// Why a preset cannot be generated for a setup.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PresetError {
    #[error("no connected monitor offers a mode")]
    NoUsableMonitor,
    #[error("no external monitor is connected")]
    NoExternalMonitor,
    #[error("no internal panel is connected")]
    NoInternalPanel,
    #[error("the lid is closed and an external monitor is connected")]
    LidClosed,
    #[error("the monitors have no resolution in common")]
    NoCommonResolution,
}

fn usable(monitor: &PresetMonitor) -> bool {
    monitor.preferred_mode.is_some() || !monitor.modes.is_empty()
}

/// Higher is better.
fn rank(mode: &Mode) -> (bool, u64, u32, Option<u32>) {
    (
        !mode.interlaced,
        u64::from(mode.width) * u64::from(mode.height),
        mode.width,
        mode.refresh.map(RefreshRate::millihertz),
    )
}

fn best(modes: impl Iterator<Item = Mode>) -> Option<Mode> {
    modes.max_by_key(rank)
}

/// The mode a monitor runs when a preset does not ask for a size.
fn default_mode(monitor: &PresetMonitor) -> Mode {
    monitor
        .preferred_mode
        .or_else(|| best(monitor.modes.iter().copied()))
        .expect("only usable monitors get here")
}

/// The mode of `size` a monitor runs in a mirror: its preferred mode if that has the size,
/// else the best of its modes of that size.
fn mode_of_size(monitor: &PresetMonitor, size: (u32, u32)) -> Mode {
    let of_size = |mode: &Mode| (mode.width, mode.height) == size;
    monitor
        .preferred_mode
        .filter(of_size)
        .or_else(|| best(monitor.modes.iter().copied().filter(of_size)))
        .expect("the size is common to all monitors")
}

fn sizes(monitor: &PresetMonitor) -> Vec<(u32, u32)> {
    monitor
        .modes
        .iter()
        .chain(&monitor.preferred_mode)
        .map(|mode| (mode.width, mode.height))
        .collect()
}

/// The highest resolution every monitor offers: the largest area, then the widest.
fn common_size(monitors: &[&PresetMonitor]) -> Option<(u32, u32)> {
    let mut common = sizes(monitors.first()?);
    for monitor in &monitors[1..] {
        let theirs = sizes(monitor);
        common.retain(|size| theirs.contains(size));
    }
    common
        .into_iter()
        .max_by_key(|&(w, h)| (u64::from(w) * u64::from(h), w))
}

/// How the used monitors, in screen order, are placed.
enum Arrangement {
    /// Each monitor right of the one before.
    Right,
    /// Each monitor below the one before.
    Down,
    /// All at 0,0.
    Stacked,
}

/// Generates `preset` for `monitors`, in the order given (the panel is moved first).
///
/// Fails when the preset has nothing to show for this setup; see [`PresetError`]. The layout
/// lists every monitor: the ones the preset does not use are disabled.
pub fn generate(
    preset: Preset,
    monitors: &[PresetMonitor],
    lid: Option<LidReading>,
) -> Result<Layout, PresetError> {
    let usable_monitors: Vec<&PresetMonitor> =
        monitors.iter().filter(|monitor| usable(monitor)).collect();
    if usable_monitors.is_empty() {
        return Err(PresetError::NoUsableMonitor);
    }
    let (panels, externals): (Vec<&PresetMonitor>, Vec<&PresetMonitor>) =
        usable_monitors.iter().partition(|monitor| monitor.internal);
    let lid_closed = lid == Some(LidReading::Lid(LidState::Closed));
    let panel_hidden = lid_closed && !externals.is_empty();
    let panels = if panel_hidden { Vec::new() } else { panels };

    let (used, arrangement): (Vec<&PresetMonitor>, Arrangement) = match preset {
        Preset::InternalOnly => {
            if panel_hidden {
                return Err(PresetError::LidClosed);
            }
            if panels.is_empty() {
                return Err(PresetError::NoInternalPanel);
            }
            (panels.clone(), Arrangement::Right)
        }
        Preset::ExternalOnly => {
            if externals.is_empty() {
                return Err(PresetError::NoExternalMonitor);
            }
            (externals.clone(), Arrangement::Right)
        }
        _ => {
            let mut all: Vec<&PresetMonitor> = panels.clone();
            all.extend(&externals);
            let arrangement = match preset {
                Preset::ExtendRight => Arrangement::Right,
                Preset::ExtendLeft => {
                    all.reverse();
                    Arrangement::Right
                }
                Preset::ExtendAbove => {
                    all.reverse();
                    Arrangement::Down
                }
                _ => Arrangement::Stacked,
            };
            (all, arrangement)
        }
    };
    if used.is_empty() {
        return Err(PresetError::NoUsableMonitor);
    }

    let modes: Vec<Mode> = if preset == Preset::Mirror {
        let size = common_size(&used).ok_or(PresetError::NoCommonResolution)?;
        used.iter().map(|m| mode_of_size(m, size)).collect()
    } else {
        used.iter().map(|m| default_mode(m)).collect()
    };

    let primary = primary_monitor(&used, &usable_monitors);
    // `used` is in screen order: left to right, or top to bottom.
    let mut offsets = vec![Position::default(); used.len()];
    let (mut x, mut y) = (0, 0);
    for (offset, mode) in offsets.iter_mut().zip(&modes) {
        *offset = Position { x, y };
        match arrangement {
            Arrangement::Right => x += to_i32(mode.width),
            Arrangement::Down => y += to_i32(mode.height),
            Arrangement::Stacked => {}
        }
    }

    let mut layout = Layout::default();
    for monitor in monitors {
        layout
            .outputs
            .insert(monitor.monitor.clone(), OutputConfig::Disabled);
    }
    for ((monitor, mode), position) in used.iter().zip(modes).zip(offsets) {
        layout.outputs.insert(
            monitor.monitor.clone(),
            OutputConfig::Enabled(OutputSettings {
                mode: RequestedMode::from(mode),
                position,
                rotation: Default::default(),
                reflection: Default::default(),
                scale: Default::default(),
                primary: monitor.monitor == *primary,
            }),
        );
    }
    Ok(layout)
}

/// The primary: the first external monitor in connection order among those `used`, else the
/// first used monitor. It does not depend on the screen order, so it stays put across presets.
fn primary_monitor<'a>(
    used: &[&'a PresetMonitor],
    connection_order: &[&'a PresetMonitor],
) -> &'a MonitorId {
    let in_use = |monitor: &&&PresetMonitor| used.iter().any(|u| u.monitor == monitor.monitor);
    let mut candidates = connection_order.iter().filter(in_use);
    let first = candidates
        .clone()
        .next()
        .map_or(&used[0].monitor, |m| &m.monitor);
    candidates
        .find(|monitor| !monitor.internal)
        .map_or(first, |monitor| &monitor.monitor)
}

fn to_i32(pixels: u32) -> i32 {
    i32::try_from(pixels).unwrap_or(i32::MAX)
}

/// Every preset with what [`generate`] makes of it, in listing order.
pub fn generate_all(
    monitors: &[PresetMonitor],
    lid: Option<LidReading>,
) -> Vec<(Preset, Result<Layout, PresetError>)> {
    Preset::ALL
        .into_iter()
        .map(|preset| (preset, generate(preset, monitors, lid)))
        .collect()
}

#[cfg(test)]
mod tests;
