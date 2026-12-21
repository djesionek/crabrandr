//! Turns a [`RandrState`] into core [`Output`]s (R-X11-1). Pure: no connection involved.

use std::collections::BTreeMap;

use crabrandr_core::model::{
    Capabilities, Connection, ConnectorName, Edid, Mode, Orientation, Output, OutputConfig,
    OutputSettings, Position, Reflection, RefreshRate, Rotation, Scale, ScaleFactor,
};
use x11rb::protocol::randr;

use crate::plan::rotation_bits;
use crate::state::{CrtcInfo, ModeInfo, OutputInfo, Property, RandrState};

/// A state that refers to something it does not contain. A consistent snapshot of one
/// server never does this.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TranslateError {
    #[error("output {output} refers to mode {mode}, which the screen does not list")]
    UnknownMode { output: ConnectorName, mode: u32 },
    #[error("output {output} is driven by CRTC {crtc}, which the screen does not list")]
    UnknownCrtc { output: ConnectorName, crtc: u32 },
}

/// Every output of `state`, in the server's order, connected or not.
///
/// A mode whose timings give no refresh rate (see [`refresh_rate`]) is reported with
/// `refresh: None`. Two mode ids that translate to the same [`Mode`] are listed once.
pub fn outputs(state: &RandrState) -> Result<Vec<Output>, TranslateError> {
    state
        .outputs
        .iter()
        .map(|output| translate_output(state, output))
        .collect()
}

/// What each output's CRTCs can do, by connector: a rotation and reflection is supported if
/// one CRTC the output can use has all its bits, and scalable if such a CRTC takes
/// transforms. The plan picks CRTCs by the same rule.
pub fn capabilities(state: &RandrState) -> BTreeMap<ConnectorName, Capabilities> {
    use Reflection::{X, Xy, Y};
    use Rotation::{Inverted, Left, Right};

    state
        .outputs
        .iter()
        .map(|output| {
            let mut orientations = Vec::new();
            for rotation in [Rotation::Normal, Left, Inverted, Right] {
                for reflection in [Reflection::Normal, X, Y, Xy] {
                    let bits = rotation_bits(rotation, reflection);
                    let mut able = state
                        .crtcs
                        .iter()
                        .filter(|crtc| output.crtcs.contains(&crtc.id))
                        .filter(|crtc| crtc.rotations & bits == bits)
                        .peekable();
                    if able.peek().is_some() {
                        orientations.push(Orientation {
                            rotation,
                            reflection,
                            scalable: able.any(|crtc| crtc.transforms),
                        });
                    }
                }
            }
            (
                ConnectorName::new(String::from_utf8_lossy(&output.name)),
                Capabilities { orientations },
            )
        })
        .collect()
}

fn translate_output(state: &RandrState, info: &OutputInfo) -> Result<Output, TranslateError> {
    let connector = ConnectorName::new(String::from_utf8_lossy(&info.name));
    let find_mode = |id: u32| {
        state
            .modes
            .iter()
            .find(|mode| mode.id == id)
            .ok_or_else(|| TranslateError::UnknownMode {
                output: connector.clone(),
                mode: id,
            })
    };

    let mut modes = Vec::with_capacity(info.modes.len());
    let mut preferred_mode = None;
    for (index, &id) in info.modes.iter().enumerate() {
        let mode = core_mode(find_mode(id)?);
        if index == 0 && info.num_preferred > 0 {
            preferred_mode = Some(mode);
        }
        if !modes.contains(&mode) {
            modes.push(mode);
        }
    }

    let current = match crtc_of(state, info, &connector)? {
        Some(crtc) if crtc.mode != 0 => OutputConfig::Enabled(OutputSettings {
            mode: core_mode(find_mode(crtc.mode)?).into(),
            position: Position {
                x: crtc.x.into(),
                y: crtc.y.into(),
            },
            rotation: rotation(crtc.rotation),
            reflection: reflection(crtc.rotation),
            scale: scale(&crtc.transform),
            primary: state.primary != 0 && state.primary == info.id,
        }),
        _ => OutputConfig::Disabled,
    };

    Ok(Output {
        connector,
        connection: connection(info.connection),
        modes,
        preferred_mode,
        current,
        edid: info.edid.as_ref().and_then(edid),
    })
}

fn crtc_of<'a>(
    state: &'a RandrState,
    info: &OutputInfo,
    connector: &ConnectorName,
) -> Result<Option<&'a CrtcInfo>, TranslateError> {
    if info.crtc == 0 {
        return Ok(None);
    }
    state
        .crtcs
        .iter()
        .find(|crtc| crtc.id == info.crtc)
        .map(Some)
        .ok_or_else(|| TranslateError::UnknownCrtc {
            output: connector.clone(),
            crtc: info.crtc,
        })
}

pub(crate) fn core_mode(mode: &ModeInfo) -> Mode {
    Mode {
        width: mode.width.into(),
        height: mode.height.into(),
        refresh: refresh_rate(mode),
        interlaced: is_interlaced(mode),
    }
}

fn has_flag(mode: &ModeInfo, flag: randr::ModeFlag) -> bool {
    mode.flags & u32::from(flag) != 0
}

fn is_interlaced(mode: &ModeInfo) -> bool {
    has_flag(mode, randr::ModeFlag::INTERLACE)
}

/// The refresh rate of `mode`: the pixel clock divided by the pixels per frame
/// (`htotal × vtotal`), rounded to the millihertz.
///
/// An interlaced mode scans half its lines per pass, so it refreshes twice as often; a
/// double-scan mode sends every line twice, so it refreshes half as often. `None` when the
/// timings give no rate: a zero clock or total, or a rate beyond what [`RefreshRate`]
/// holds.
pub fn refresh_rate(mode: &ModeInfo) -> Option<RefreshRate> {
    let mut numerator = u64::from(mode.dot_clock) * 1000;
    let mut denominator = u64::from(mode.htotal) * u64::from(mode.vtotal);
    if is_interlaced(mode) {
        numerator *= 2;
    }
    if has_flag(mode, randr::ModeFlag::DOUBLE_SCAN) {
        denominator *= 2;
    }
    if denominator == 0 {
        return None;
    }
    let millihertz = (numerator + denominator / 2) / denominator;
    RefreshRate::from_millihertz(u32::try_from(millihertz).ok()?)
}

pub(crate) fn connection(state: u8) -> Connection {
    match randr::Connection::from(state) {
        randr::Connection::CONNECTED => Connection::Connected,
        randr::Connection::DISCONNECTED => Connection::Disconnected,
        _ => Connection::Unknown,
    }
}

fn has_rotation(bits: u16, flag: randr::Rotation) -> bool {
    bits & u16::from(flag) != 0
}

/// RandR's rotations are counter-clockwise, as `xrandr --rotate` names them.
fn rotation(bits: u16) -> Rotation {
    if has_rotation(bits, randr::Rotation::ROTATE90) {
        Rotation::Left
    } else if has_rotation(bits, randr::Rotation::ROTATE180) {
        Rotation::Inverted
    } else if has_rotation(bits, randr::Rotation::ROTATE270) {
        Rotation::Right
    } else {
        Rotation::Normal
    }
}

fn reflection(bits: u16) -> Reflection {
    match (
        has_rotation(bits, randr::Rotation::REFLECT_X),
        has_rotation(bits, randr::Rotation::REFLECT_Y),
    ) {
        (false, false) => Reflection::Normal,
        (true, false) => Reflection::X,
        (false, true) => Reflection::Y,
        (true, true) => Reflection::Xy,
    }
}

/// The scale a CRTC transform applies, as `xrandr --scale` sets it: the diagonal entries
/// for x and y, each divided by the bottom-right one.
///
/// The model knows only scaling (SPEC §1), so the other entries of the matrix (shear,
/// translation, keystone) are not reported. A factor that is not positive or out of range
/// is reported as 1.
fn scale(transform: &[i32; 9]) -> Scale {
    let factor = |entry: i32| {
        (transform[8] > 0)
            .then(|| i64::from(entry) * (1 << 16) / i64::from(transform[8]))
            .and_then(|fixed| u32::try_from(fixed).ok())
            .and_then(ScaleFactor::from_fixed)
            .unwrap_or(ScaleFactor::ONE)
    };
    Scale {
        x: factor(transform[0]),
        y: factor(transform[4]),
    }
}

/// The raw EDID in an `EDID` property: its bytes, if it holds any as 8-bit items.
fn edid(property: &Property) -> Option<Edid> {
    (property.format == 8 && !property.data.is_empty()).then(|| Edid::new(property.data.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONNECTED: u8 = 0;
    const DISCONNECTED: u8 = 1;
    const INTERLACE: u32 = 1 << 4;
    const DOUBLE_SCAN: u32 = 1 << 5;
    const ROTATE_0: u16 = 1;
    const ROTATE_90: u16 = 1 << 1;
    const ROTATE_180: u16 = 1 << 2;
    const ROTATE_270: u16 = 1 << 3;
    const REFLECT_X: u16 = 1 << 4;
    const REFLECT_Y: u16 = 1 << 5;
    const ONE: i32 = 1 << 16;
    const INTEGER_ATOM: u32 = 19;

    /// CEA 1920x1080 at 60 Hz: 148.5 MHz over 2200 × 1125.
    fn mode_1080p60(id: u32) -> ModeInfo {
        ModeInfo {
            id,
            width: 1920,
            height: 1080,
            dot_clock: 148_500_000,
            htotal: 2200,
            vtotal: 1125,
            flags: 0b1010, // -hsync -vsync, which do not change the rate
        }
    }

    /// CVT reduced blanking 2560x1440 at 59.951 Hz.
    fn mode_1440p(id: u32) -> ModeInfo {
        ModeInfo {
            id,
            width: 2560,
            height: 1440,
            dot_clock: 241_500_000,
            htotal: 2720,
            vtotal: 1481,
            flags: 0,
        }
    }

    /// CEA 1920x1080i at 60 fields per second: 74.25 MHz over 2200 × 1125, interlaced.
    fn mode_1080i60(id: u32) -> ModeInfo {
        ModeInfo {
            dot_clock: 74_250_000,
            flags: INTERLACE,
            ..mode_1080p60(id)
        }
    }

    fn rate(millihertz: u32) -> RefreshRate {
        RefreshRate::from_millihertz(millihertz).unwrap()
    }

    fn core(width: u32, height: u32, millihertz: u32, interlaced: bool) -> Mode {
        Mode {
            width,
            height,
            refresh: Some(rate(millihertz)),
            interlaced,
        }
    }

    fn edid_property(bytes: &[u8]) -> Property {
        Property {
            type_atom: INTEGER_ATOM,
            format: 8,
            data: bytes.to_vec(),
        }
    }

    fn crtc(id: u32, mode: u32) -> CrtcInfo {
        CrtcInfo {
            id,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            mode,
            rotation: ROTATE_0,
            rotations: ROTATE_0,
            transform: CrtcInfo::IDENTITY,
            filter: Vec::new(),
            filter_params: Vec::new(),
            transforms: true,
        }
    }

    /// A laptop panel on, an external monitor on (rotated, scaled, primary, left of the
    /// panel), and a connector with nothing plugged in.
    fn docked() -> RandrState {
        RandrState {
            outputs: vec![
                OutputInfo {
                    id: 0x41,
                    name: b"eDP-1".to_vec(),
                    connection: CONNECTED,
                    crtc: 0x30,
                    modes: vec![1, 2],
                    num_preferred: 1,
                    crtcs: vec![],
                    clones: vec![],
                    edid: Some(edid_property(&[0x00, 0xff, 0xff, 0xff])),
                },
                OutputInfo {
                    id: 0x42,
                    name: b"DP-2".to_vec(),
                    connection: CONNECTED,
                    crtc: 0x31,
                    modes: vec![3, 1, 4],
                    num_preferred: 1,
                    crtcs: vec![],
                    clones: vec![],
                    edid: Some(edid_property(&[0x00, 0xff, 0x10])),
                },
                OutputInfo {
                    id: 0x43,
                    name: b"HDMI-1".to_vec(),
                    connection: DISCONNECTED,
                    crtc: 0,
                    modes: vec![],
                    num_preferred: 0,
                    crtcs: vec![],
                    clones: vec![],
                    edid: None,
                },
            ],
            crtcs: vec![
                CrtcInfo {
                    x: 2560,
                    y: 0,
                    ..crtc(0x30, 1)
                },
                CrtcInfo {
                    x: 0,
                    y: -120,
                    rotation: ROTATE_90 | REFLECT_X,
                    transform: [ONE * 3 / 2, 0, 0, 0, ONE * 5 / 4, 0, 0, 0, ONE],
                    ..crtc(0x31, 3)
                },
                crtc(0x32, 0),
            ],
            modes: vec![
                mode_1080p60(1),
                ModeInfo {
                    width: 1280,
                    height: 720,
                    dot_clock: 74_250_000,
                    htotal: 1650,
                    vtotal: 750,
                    ..mode_1080p60(2)
                },
                mode_1440p(3),
                mode_1080i60(4),
            ],
            primary: 0x42,
        }
    }

    #[test]
    fn an_output_can_do_what_one_of_its_crtcs_can() {
        let mut state = docked();
        state.outputs[0].crtcs = vec![0x30, 0x31];
        state.outputs[1].crtcs = vec![0x31];
        state.crtcs[0].rotations = ROTATE_0 | ROTATE_90;
        state.crtcs[1].rotations = ROTATE_0 | REFLECT_X;
        state.crtcs[1].transforms = false;

        let able = capabilities(&state);
        let of = |connector: &str| {
            able[&ConnectorName::new(connector)]
                .orientations
                .iter()
                .map(|o| (o.rotation, o.reflection, o.scalable))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            of("eDP-1"),
            [
                (Rotation::Normal, Reflection::Normal, true),
                (Rotation::Normal, Reflection::X, false),
                (Rotation::Left, Reflection::Normal, true),
            ]
        );
        assert_eq!(
            of("DP-2"),
            [
                (Rotation::Normal, Reflection::Normal, false),
                (Rotation::Normal, Reflection::X, false),
            ]
        );
        // No CRTC, nothing it can do.
        assert!(of("HDMI-1").is_empty());
    }

    #[test]
    fn fills_every_r_x11_1_field_of_connected_outputs() {
        let outputs = outputs(&docked()).unwrap();
        let external = &outputs[1];

        assert_eq!(external.connector.as_str(), "DP-2");
        assert_eq!(external.connection, Connection::Connected);
        assert_eq!(
            external.modes,
            [
                core(2560, 1440, 59_951, false),
                core(1920, 1080, 60_000, false),
                core(1920, 1080, 60_000, true),
            ]
        );
        assert_eq!(
            external.preferred_mode,
            Some(core(2560, 1440, 59_951, false))
        );
        assert_eq!(
            external.current,
            OutputConfig::Enabled(OutputSettings {
                mode: core(2560, 1440, 59_951, false).into(),
                position: Position { x: 0, y: -120 },
                rotation: Rotation::Left,
                reflection: Reflection::X,
                scale: Scale::new(1.5, 1.25).unwrap(),
                primary: true,
            })
        );
        assert_eq!(external.edid, Some(Edid::new([0x00, 0xff, 0x10])));

        let panel = &outputs[0];
        assert_eq!(panel.connector.as_str(), "eDP-1");
        assert_eq!(panel.preferred_mode, Some(core(1920, 1080, 60_000, false)));
        assert_eq!(panel.modes.len(), 2);
        let settings = panel.current.settings().unwrap();
        assert_eq!(settings.position, Position { x: 2560, y: 0 });
        assert_eq!(settings.rotation, Rotation::Normal);
        assert_eq!(settings.reflection, Reflection::Normal);
        assert_eq!(settings.scale, Scale::ONE);
        assert!(!settings.primary);
    }

    #[test]
    fn fills_every_r_x11_1_field_of_disconnected_outputs() {
        let outputs = outputs(&docked()).unwrap();
        assert_eq!(outputs.len(), 3);
        assert_eq!(
            outputs[2],
            Output {
                connector: ConnectorName::new("HDMI-1"),
                connection: Connection::Disconnected,
                modes: vec![],
                preferred_mode: None,
                current: OutputConfig::Disabled,
                edid: None,
            }
        );
    }

    #[test]
    fn disconnected_output_still_driven_by_a_crtc_is_reported_as_enabled() {
        let mut state = docked();
        state.outputs[1].connection = DISCONNECTED;
        state.outputs[1].edid = None;
        let external = &outputs(&state).unwrap()[1];
        assert_eq!(external.connection, Connection::Disconnected);
        assert!(external.current.is_enabled());
        assert_eq!(external.edid, None);
    }

    #[test]
    fn unknown_connection_state_is_reported() {
        let mut state = docked();
        state.outputs[2].connection = 2;
        assert_eq!(outputs(&state).unwrap()[2].connection, Connection::Unknown);
    }

    #[test]
    fn output_on_a_crtc_without_mode_is_disabled() {
        let mut state = docked();
        state.outputs[2].crtc = 0x32;
        assert_eq!(outputs(&state).unwrap()[2].current, OutputConfig::Disabled);
    }

    #[test]
    fn no_primary_output_means_no_output_is_primary() {
        let mut state = docked();
        state.primary = 0;
        for output in outputs(&state).unwrap() {
            assert!(output.current.settings().is_none_or(|s| !s.primary));
        }
    }

    #[test]
    fn refresh_rate_comes_from_clock_and_totals() {
        assert_eq!(refresh_rate(&mode_1080p60(1)), Some(rate(60_000)));
        // 241.5 MHz / (2720 × 1481) = 59.9511… Hz.
        assert_eq!(refresh_rate(&mode_1440p(1)), Some(rate(59_951)));
        // NTSC-style 59.94: 148.3516 MHz / (2200 × 1125) = 59.9400… Hz.
        let ntsc = ModeInfo {
            dot_clock: 148_351_648,
            ..mode_1080p60(1)
        };
        assert_eq!(refresh_rate(&ntsc), Some(rate(59_940)));
    }

    #[test]
    fn interlaced_mode_counts_fields() {
        // 74.25 MHz / (2200 × 1125) is 30 frames, so 60 fields per second.
        assert_eq!(refresh_rate(&mode_1080i60(1)), Some(rate(60_000)));
    }

    #[test]
    fn double_scan_mode_halves_the_rate() {
        // 320x200 sent as 640x400 lines: 25.175 MHz / (800 × 449) = 70.086 Hz per scan.
        let mode = ModeInfo {
            id: 1,
            width: 320,
            height: 200,
            dot_clock: 25_175_000,
            htotal: 800,
            vtotal: 449,
            flags: DOUBLE_SCAN,
        };
        assert_eq!(refresh_rate(&mode), Some(rate(35_043)));
        let both = ModeInfo {
            flags: DOUBLE_SCAN | INTERLACE,
            ..mode
        };
        assert_eq!(refresh_rate(&both), Some(rate(70_086)));
    }

    #[test]
    fn mode_without_timings_has_no_rate() {
        for mode in [
            ModeInfo {
                dot_clock: 0,
                ..mode_1080p60(1)
            },
            ModeInfo {
                htotal: 0,
                ..mode_1080p60(1)
            },
            ModeInfo {
                vtotal: 0,
                ..mode_1080p60(1)
            },
            ModeInfo {
                dot_clock: u32::MAX,
                htotal: 1,
                vtotal: 1,
                ..mode_1080p60(1)
            },
        ] {
            assert_eq!(refresh_rate(&mode), None, "{mode:?}");
        }
    }

    #[test]
    fn zero_clock_mode_is_kept_without_a_rate() {
        // Xvfb's only mode has a pixel clock of 0.
        let virtual_mode = ModeInfo {
            id: 7,
            width: 1280,
            height: 1024,
            dot_clock: 0,
            htotal: 0,
            vtotal: 0,
            flags: 0,
        };
        let state = RandrState {
            outputs: vec![OutputInfo {
                id: 0x50,
                name: b"screen".to_vec(),
                connection: CONNECTED,
                crtc: 0x60,
                modes: vec![7],
                num_preferred: 1,
                crtcs: vec![],
                clones: vec![],
                edid: None,
            }],
            crtcs: vec![crtc(0x60, 7)],
            modes: vec![virtual_mode],
            primary: 0,
        };
        let without_rate = Mode {
            width: 1280,
            height: 1024,
            refresh: None,
            interlaced: false,
        };
        let output = &outputs(&state).unwrap()[0];
        assert_eq!(output.modes, [without_rate]);
        assert_eq!(output.preferred_mode, Some(without_rate));
        let current = output.current.settings().unwrap().mode;
        assert_eq!((current.width, current.height), (1280, 1024));
        assert_eq!(current.refresh, None);
    }

    #[test]
    fn modes_with_and_without_a_rate_are_listed_together() {
        let mut state = docked();
        state.modes[0].dot_clock = 0;
        let panel = &outputs(&state).unwrap()[0];
        let without_rate = Mode {
            refresh: None,
            ..core(1920, 1080, 60_000, false)
        };
        assert_eq!(panel.modes, [without_rate, core(1280, 720, 60_000, false)]);
        assert_eq!(panel.preferred_mode, Some(without_rate));
        assert_eq!(panel.current.settings().unwrap().mode, without_rate.into());
    }

    #[test]
    fn preferred_mode_is_the_first_listed_mode_if_any_is_preferred() {
        let mut state = docked();
        state.outputs[0].num_preferred = 2;
        assert_eq!(
            outputs(&state).unwrap()[0].preferred_mode,
            Some(core(1920, 1080, 60_000, false))
        );
        state.outputs[0].num_preferred = 0;
        assert_eq!(outputs(&state).unwrap()[0].preferred_mode, None);
    }

    #[test]
    fn mode_ids_with_equal_modes_are_listed_once() {
        let mut state = docked();
        state.modes.push(ModeInfo {
            flags: 0b0101, // +hsync +vsync: different timings, same core mode
            ..mode_1080p60(5)
        });
        state.outputs[0].modes.push(5);
        assert_eq!(
            outputs(&state).unwrap()[0].modes,
            [
                core(1920, 1080, 60_000, false),
                core(1280, 720, 60_000, false)
            ]
        );
    }

    #[test]
    fn rotation_and_reflection_bits_translate() {
        for (bits, rotated, reflected) in [
            (ROTATE_0, Rotation::Normal, Reflection::Normal),
            (ROTATE_90, Rotation::Left, Reflection::Normal),
            (ROTATE_180, Rotation::Inverted, Reflection::Normal),
            (ROTATE_270, Rotation::Right, Reflection::Normal),
            (ROTATE_0 | REFLECT_X, Rotation::Normal, Reflection::X),
            (ROTATE_270 | REFLECT_Y, Rotation::Right, Reflection::Y),
            (
                ROTATE_180 | REFLECT_X | REFLECT_Y,
                Rotation::Inverted,
                Reflection::Xy,
            ),
        ] {
            assert_eq!(
                (rotation(bits), reflection(bits)),
                (rotated, reflected),
                "{bits:#b}"
            );
        }
    }

    #[test]
    fn scale_is_read_from_the_transform_diagonal() {
        assert_eq!(scale(&CrtcInfo::IDENTITY), Scale::ONE);
        assert_eq!(
            scale(&[2 * ONE, 0, 0, 0, ONE / 2, 0, 0, 0, ONE]),
            Scale::new(2.0, 0.5).unwrap()
        );
        // A matrix scaled as a whole describes the same transform.
        assert_eq!(
            scale(&[4 * ONE, 0, 0, 0, 3 * ONE, 0, 0, 0, 2 * ONE]),
            Scale::new(2.0, 1.5).unwrap()
        );
        // 0.8 is not exact in 16.16; the fixed-point value read back must match.
        let factor = ScaleFactor::from_f64(0.8).unwrap().to_fixed() as i32;
        assert_eq!(
            scale(&[factor, 0, 0, 0, factor, 0, 0, 0, ONE]),
            Scale::uniform(0.8).unwrap()
        );
    }

    #[test]
    fn unusable_transform_factors_read_as_one() {
        assert_eq!(scale(&[-ONE, 0, 0, 0, 0, 0, 0, 0, ONE]), Scale::ONE);
        assert_eq!(scale(&[2 * ONE, 0, 0, 0, 2 * ONE, 0, 0, 0, 0]), Scale::ONE);
        assert_eq!(
            scale(&[2 * ONE, 0, 0, 0, 2 * ONE, 0, 0, 0, -ONE]),
            Scale::ONE
        );
    }

    #[test]
    fn edid_needs_eight_bit_items() {
        assert_eq!(edid(&edid_property(&[1, 2, 3])), Some(Edid::new([1, 2, 3])));
        assert_eq!(edid(&edid_property(&[])), None);
        let wide = Property {
            format: 32,
            ..edid_property(&[1, 2, 3, 4])
        };
        assert_eq!(edid(&wide), None);
    }

    #[test]
    fn connector_name_survives_invalid_utf8() {
        let mut state = docked();
        state.outputs[2].name = b"DP-\xff".to_vec();
        assert_eq!(
            outputs(&state).unwrap()[2].connector.as_str(),
            "DP-\u{fffd}"
        );
    }

    #[test]
    fn dangling_references_are_errors() {
        let mut state = docked();
        state.outputs[0].modes.push(99);
        assert_eq!(
            outputs(&state),
            Err(TranslateError::UnknownMode {
                output: ConnectorName::new("eDP-1"),
                mode: 99
            })
        );

        let mut state = docked();
        state.outputs[2].crtc = 0x99;
        assert_eq!(
            outputs(&state),
            Err(TranslateError::UnknownCrtc {
                output: ConnectorName::new("HDMI-1"),
                crtc: 0x99
            })
        );

        let mut state = docked();
        state.crtcs[0].mode = 42;
        assert!(matches!(
            outputs(&state),
            Err(TranslateError::UnknownMode { mode: 42, .. })
        ));
    }
}
