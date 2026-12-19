//! JSON shapes owned by the CLI. They are written by hand, field by field, so the output
//! stays as `docs/CLI.md` documents it when the serde layout of a core type changes.

use crabrandr_core::model::{OutputConfig, Reflection, Rotation};
use serde::Serialize;

/// How an output is configured. A disabled output has only `enabled: false`.
#[derive(Serialize)]
pub(super) struct OutputJson {
    enabled: bool,
    #[serde(flatten)]
    settings: Option<SettingsJson>,
}

#[derive(Serialize)]
struct SettingsJson {
    width: u32,
    height: u32,
    refresh_hz: Option<f64>,
    interlaced: bool,
    x: i32,
    y: i32,
    rotation: &'static str,
    reflection: &'static str,
    scale_x: f64,
    scale_y: f64,
    primary: bool,
}

impl From<&OutputConfig> for OutputJson {
    fn from(config: &OutputConfig) -> Self {
        Self {
            enabled: config.is_enabled(),
            settings: config.settings().map(|s| SettingsJson {
                width: s.mode.width,
                height: s.mode.height,
                refresh_hz: s.mode.refresh.map(|rate| rate.hz()),
                interlaced: s.mode.interlaced,
                x: s.position.x,
                y: s.position.y,
                rotation: match s.rotation {
                    Rotation::Normal => "normal",
                    Rotation::Left => "left",
                    Rotation::Inverted => "inverted",
                    Rotation::Right => "right",
                },
                reflection: match s.reflection {
                    Reflection::Normal => "normal",
                    Reflection::X => "x",
                    Reflection::Y => "y",
                    Reflection::Xy => "xy",
                },
                scale_x: s.scale.x.to_f64(),
                scale_y: s.scale.y.to_f64(),
                primary: s.primary,
            }),
        }
    }
}
