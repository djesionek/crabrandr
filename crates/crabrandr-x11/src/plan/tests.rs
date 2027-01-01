//! Planning tests on hand-built states.
//!
//! [`run`] plans, then replays the plan on a model of the server that checks after every
//! request what RandR checks: every enabled CRTC within the screen, an output on one CRTC
//! only, possible CRTCs, clones, supported rotations, the screen size range. It then reads
//! the result back through [`translate`] and compares it with the layout, and plans again,
//! which must need no request.

use std::collections::BTreeMap;

use crabrandr_core::model::{LayoutError, RefreshRate, Scale};

use super::*;
use crate::translate;

const CONNECTED: u8 = 0;
const DISCONNECTED: u8 = 1;
pub(crate) const ROTATE_0: u16 = 1;
pub(crate) const ROTATE_90: u16 = 1 << 1;
pub(crate) const ROTATE_180: u16 = 1 << 2;
const ROTATE_270: u16 = 1 << 3;
const REFLECT_X: u16 = 1 << 4;
const ALL_ROTATIONS: u16 = 0b11_1111;
pub(crate) const ONE: i32 = 1 << 16;

/// 1920x1080 at 60 Hz.
pub(crate) const M1080: u32 = 1;
/// 1920x1080 at 50 Hz.
const M1080_50: u32 = 2;
/// 2560x1440 at 59.951 Hz.
pub(crate) const M1440: u32 = 3;
/// 1280x720 at 60 Hz.
const M720: u32 = 4;
/// 1920x1080 at 60 Hz with other sync flags: the same core mode as [`M1080`].
const M1080_ALT: u32 = 5;
/// 1280x1024 without timings, as Xvfb reports it.
const VIRTUAL: u32 = 6;

pub(crate) const EDP: u32 = 0x41;
pub(crate) const DP1: u32 = 0x42;
pub(crate) const DP2: u32 = 0x43;
const HDMI: u32 = 0x44;

pub(crate) const C0: u32 = 0x30;
pub(crate) const C1: u32 = 0x31;
pub(crate) const C2: u32 = 0x32;

fn mode(id: u32, width: u16, height: u16, dot_clock: u32, htotal: u16, vtotal: u16) -> ModeInfo {
    ModeInfo {
        id,
        width,
        height,
        dot_clock,
        htotal,
        vtotal,
        flags: 0,
    }
}

fn modes() -> Vec<ModeInfo> {
    vec![
        mode(M1080, 1920, 1080, 148_500_000, 2200, 1125),
        mode(M1080_50, 1920, 1080, 148_500_000, 2640, 1125),
        mode(M1440, 2560, 1440, 241_500_000, 2720, 1481),
        mode(M720, 1280, 720, 74_250_000, 1650, 750),
        ModeInfo {
            flags: 0b0101,
            ..mode(M1080_ALT, 1920, 1080, 148_500_000, 2200, 1125)
        },
        mode(VIRTUAL, 1280, 1024, 0, 0, 0),
    ]
}

fn output(id: u32, name: &str, modes: &[u32]) -> OutputInfo {
    OutputInfo {
        id,
        name: name.as_bytes().to_vec(),
        connection: CONNECTED,
        crtc: 0,
        modes: modes.to_vec(),
        num_preferred: 1,
        crtcs: vec![C0, C1, C2],
        clones: vec![],
        edid: None,
    }
}

fn crtc_off(id: u32) -> CrtcInfo {
    CrtcInfo {
        id,
        x: 0,
        y: 0,
        width: 0,
        height: 0,
        mode: 0,
        rotation: ROTATE_0,
        rotations: ALL_ROTATIONS,
        transform: CrtcInfo::IDENTITY,
        filter: Vec::new(),
        filter_params: Vec::new(),
        transforms: true,
    }
}

/// A laptop with three CRTCs, its panel and two external monitors connected, everything
/// off, and an empty HDMI connector.
fn machine() -> RandrState {
    RandrState {
        outputs: vec![
            output(EDP, "eDP-1", &[M1080, M1080_50, M720]),
            output(DP1, "DP-1", &[M1440, M1080, M720]),
            output(DP2, "DP-2", &[M1440, M1080]),
            OutputInfo {
                connection: DISCONNECTED,
                num_preferred: 0,
                ..output(HDMI, "HDMI-1", &[])
            },
        ],
        crtcs: vec![crtc_off(C0), crtc_off(C1), crtc_off(C2)],
        modes: modes(),
        primary: 0,
    }
}

/// The footprint of a mode, computed apart from the planner: in floating point, from the
/// transform as the server holds it.
pub(crate) fn footprint(
    state: &RandrState,
    mode: u32,
    rotation: u16,
    transform: &[i32; 9],
) -> (u16, u16) {
    let mode = state.modes.iter().find(|info| info.id == mode).unwrap();
    let (width, height) = if rotation & (ROTATE_90 | ROTATE_270) != 0 {
        (mode.height, mode.width)
    } else {
        (mode.width, mode.height)
    };
    let scale = |pixels: u16, entry: i32| {
        (f64::from(pixels) * f64::from(entry) / f64::from(transform[8])).ceil() as u16
    };
    (scale(width, transform[0]), scale(height, transform[4]))
}

/// Turns `output` on, on `crtc`, consistently on both sides.
pub(crate) fn light(
    state: &mut RandrState,
    output: u32,
    crtc: u32,
    mode: u32,
    (x, y): (i16, i16),
    rotation: u16,
    transform: [i32; 9],
) {
    let (width, height) = footprint(state, mode, rotation, &transform);
    let info = state.crtcs.iter_mut().find(|info| info.id == crtc).unwrap();
    *info = CrtcInfo {
        x,
        y,
        width,
        height,
        mode,
        rotation,
        transform,
        ..info.clone()
    };
    state
        .outputs
        .iter_mut()
        .find(|info| info.id == output)
        .unwrap()
        .crtc = crtc;
}

pub(crate) fn screen(width: u16, height: u16) -> ScreenInfo {
    ScreenInfo {
        width,
        height,
        // 4 pixels per millimetre, so the expected sizes are easy to check.
        width_mm: u32::from(width) / 4,
        height_mm: u32::from(height) / 4,
        min_width: 320,
        min_height: 200,
        max_width: 8192,
        max_height: 8192,
    }
}

/// The fixture "single": the panel alone, 1920x1080 at 0,0.
pub(crate) fn single() -> (RandrState, ScreenInfo) {
    let mut state = machine();
    light(
        &mut state,
        EDP,
        C0,
        M1080,
        (0, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    (state, screen(1920, 1080))
}

/// The fixture "dual": the panel at 0,0 and DP-1 at 2560x1440 right of it, primary.
pub(crate) fn dual() -> (RandrState, ScreenInfo) {
    let (mut state, _) = single();
    light(
        &mut state,
        DP1,
        C1,
        M1440,
        (1920, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    state.primary = DP1;
    (state, screen(4480, 1440))
}

/// The fixture "triple": the panel, then DP-1 and DP-2 at 2560x1440 side by side.
pub(crate) fn triple() -> (RandrState, ScreenInfo) {
    let (mut state, _) = dual();
    light(
        &mut state,
        DP2,
        C2,
        M1440,
        (4480, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    (state, screen(7040, 1440))
}

/// The fixture "rotated and scaled": the panel scaled by 1.5, DP-1 rotated left and
/// mirrored right of it.
pub(crate) fn rotated_scaled() -> (RandrState, ScreenInfo) {
    let mut state = machine();
    let half_again = [ONE * 3 / 2, 0, 0, 0, ONE * 3 / 2, 0, 0, 0, ONE];
    light(&mut state, EDP, C0, M1080, (0, 0), ROTATE_0, half_again);
    light(
        &mut state,
        DP1,
        C1,
        M1440,
        (2880, 0),
        ROTATE_90 | REFLECT_X,
        CrtcInfo::IDENTITY,
    );
    (state, screen(4320, 2560))
}

pub(crate) fn settings(width: u32, height: u32, x: i32, y: i32) -> OutputSettings {
    OutputSettings {
        mode: RequestedMode {
            width,
            height,
            refresh: None,
            interlaced: false,
        },
        position: Position { x, y },
        rotation: Rotation::Normal,
        reflection: Reflection::Normal,
        scale: Scale::ONE,
        primary: false,
    }
}

pub(crate) fn primary(settings: OutputSettings) -> OutputSettings {
    OutputSettings {
        primary: true,
        ..settings
    }
}

pub(crate) fn layout(outputs: &[(&str, Option<OutputSettings>)]) -> ResolvedLayout {
    ResolvedLayout {
        outputs: outputs
            .iter()
            .map(|(name, settings)| {
                let config = settings.map_or(OutputConfig::Disabled, OutputConfig::Enabled);
                (ConnectorName::new(*name), config)
            })
            .collect(),
    }
}

/// What the dual fixture shows, as a layout.
pub(crate) fn dual_layout() -> ResolvedLayout {
    layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
    ])
}

/// A model of the server that checks every request the way RandR does.
struct Server {
    state: RandrState,
    screen: ScreenInfo,
    pending: BTreeMap<u32, [i32; 9]>,
}

impl Server {
    fn crtc(&self, id: u32) -> &CrtcInfo {
        self.state.crtcs.iter().find(|crtc| crtc.id == id).unwrap()
    }

    fn output(&self, id: u32) -> &OutputInfo {
        self.state
            .outputs
            .iter()
            .find(|output| output.id == id)
            .unwrap()
    }

    fn assert_fits(&self, crtc: &CrtcInfo, (width, height): (u16, u16), when: &str) {
        assert!(
            crtc.mode == 0
                || (i32::from(crtc.x) + i32::from(crtc.width) <= i32::from(width)
                    && i32::from(crtc.y) + i32::from(crtc.height) <= i32::from(height)),
            "{when}: CRTC {:#x} at {},{} size {}x{} reaches past the screen {width}x{height}",
            crtc.id,
            crtc.x,
            crtc.y,
            crtc.width,
            crtc.height,
        );
    }

    fn send(&mut self, planned: &PlannedRequest) {
        match (&planned.request, planned.step) {
            (
                Request::SetCrtcTransform {
                    crtc,
                    transform,
                    filter,
                },
                ApplyStep::Scale,
            ) => {
                assert!(
                    self.crtc(*crtc).transforms,
                    "BadValue: no transform support"
                );
                let identity = *transform == CrtcInfo::IDENTITY;
                assert_eq!(*filter == Filter::nearest(), identity, "{planned:?}");
                self.pending.insert(*crtc, *transform);
            }
            (Request::SetCrtcConfig(config), ApplyStep::Disable) => {
                assert_eq!((config.mode, config.outputs.len()), (0, 0), "{planned:?}");
                let crtc = config.crtc;
                for output in &mut self.state.outputs {
                    if output.crtc == crtc {
                        output.crtc = 0;
                    }
                }
                let info = self
                    .state
                    .crtcs
                    .iter_mut()
                    .find(|info| info.id == crtc)
                    .unwrap();
                *info = CrtcInfo {
                    mode: 0,
                    width: 0,
                    height: 0,
                    ..info.clone()
                };
            }
            (Request::SetCrtcConfig(config), ApplyStep::Configure) => self.configure(config),
            (
                &Request::SetScreenSize {
                    width,
                    height,
                    width_mm,
                    height_mm,
                },
                ApplyStep::ScreenSize,
            ) => {
                let screen = self.screen;
                assert!(
                    (screen.min_width..=screen.max_width).contains(&width)
                        && (screen.min_height..=screen.max_height).contains(&height),
                    "screen {width}x{height} outside the range"
                );
                assert!(width_mm > 0 && height_mm > 0);
                for crtc in &self.state.crtcs {
                    self.assert_fits(crtc, (width, height), "resize");
                }
                self.screen = ScreenInfo {
                    width,
                    height,
                    width_mm,
                    height_mm,
                    ..screen
                };
            }
            (&Request::SetOutputPrimary { output }, ApplyStep::Primary) => {
                self.state.primary = output;
            }
            _ => panic!("request and step do not match: {planned:?}"),
        }
    }

    fn configure(&mut self, config: &CrtcConfig) {
        let crtc = self.crtc(config.crtc).clone();
        let transform = match self.pending.remove(&config.crtc) {
            Some(transform) => transform,
            None if !crtc.transforms => crtc.transform,
            None => panic!("a configure comes right after its transform"),
        };
        assert_ne!(config.mode, 0);
        assert_eq!(
            crtc.rotations & config.rotation,
            config.rotation,
            "rotation not supported"
        );
        for &id in &config.outputs {
            let output = self.output(id);
            assert!(output.crtcs.contains(&config.crtc), "CRTC not possible");
            assert!(output.modes.contains(&config.mode), "mode not offered");
            assert!(
                output.crtc == 0 || output.crtc == config.crtc || self.crtc(output.crtc).mode == 0,
                "output {id:#x} is still on CRTC {:#x}",
                output.crtc
            );
            for &other in &config.outputs {
                assert!(other == id || output.clones.contains(&other), "not clones");
            }
        }
        let (width, height) = footprint(&self.state, config.mode, config.rotation, &transform);
        let lit = CrtcInfo {
            x: config.x,
            y: config.y,
            width,
            height,
            mode: config.mode,
            rotation: config.rotation,
            transform,
            ..crtc
        };
        self.assert_fits(&lit, (self.screen.width, self.screen.height), "configure");
        *self
            .state
            .crtcs
            .iter_mut()
            .find(|info| info.id == config.crtc)
            .unwrap() = lit;
        for output in &mut self.state.outputs {
            if config.outputs.contains(&output.id) {
                output.crtc = config.crtc;
            } else if output.crtc == config.crtc {
                output.crtc = 0;
            }
        }
    }
}

/// Plans `layout` on the state, replays the plan on a checking model of the server and
/// checks the outcome (see the module docs). Returns the plan.
#[track_caller]
fn run((state, screen): (RandrState, ScreenInfo), layout: &ResolvedLayout) -> Vec<PlannedRequest> {
    let requests = plan(&state, &screen, layout, SizeCheck::Sound).unwrap();
    let mut server = Server {
        state,
        screen,
        pending: BTreeMap::new(),
    };
    for request in &requests {
        server.send(request);
    }

    let mut extent = (u32::from(screen.min_width), u32::from(screen.min_height));
    for output in translate::outputs(&server.state).unwrap() {
        let wanted = layout
            .outputs
            .get(&output.connector)
            .and_then(OutputConfig::settings);
        let Some(wanted) = wanted else {
            assert!(!output.current.is_enabled(), "{} left on", output.connector);
            continue;
        };
        let current = output.current.settings().unwrap();
        let mode = current.mode;
        assert_eq!(
            (mode.width, mode.height, mode.interlaced),
            (
                wanted.mode.width,
                wanted.mode.height,
                wanted.mode.interlaced
            ),
            "{}",
            output.connector
        );
        assert!(
            wanted
                .mode
                .refresh
                .is_none_or(|rate| mode.refresh == Some(rate))
        );
        assert_eq!(
            OutputSettings {
                mode: wanted.mode,
                ..*current
            },
            *wanted,
            "{}",
            output.connector
        );
        let info = server
            .state
            .outputs
            .iter()
            .find(|info| info.name == output.connector.as_str().as_bytes())
            .unwrap();
        let crtc = server.crtc(info.crtc);
        extent.0 = extent
            .0
            .max((i32::from(crtc.x) + i32::from(crtc.width)) as u32);
        extent.1 = extent
            .1
            .max((i32::from(crtc.y) + i32::from(crtc.height)) as u32);
    }
    assert_eq!(
        (
            u32::from(server.screen.width),
            u32::from(server.screen.height)
        ),
        extent,
        "the screen is the bounding box"
    );
    assert_eq!(
        plan(&server.state, &server.screen, layout, SizeCheck::Sound),
        Ok(vec![]),
        "planning again needs no request"
    );
    requests
}

/// The plan as (step, output, CRTC) triples, for comparing orders.
fn steps(requests: &[PlannedRequest]) -> Vec<(ApplyStep, Option<&str>, u32)> {
    requests
        .iter()
        .map(|request| {
            let crtc = match &request.request {
                Request::SetCrtcConfig(config) => config.crtc,
                Request::SetCrtcTransform { crtc, .. } => *crtc,
                Request::SetScreenSize { .. } | Request::SetOutputPrimary { .. } => 0,
            };
            (
                request.step,
                request.output.as_ref().map(ConnectorName::as_str),
                crtc,
            )
        })
        .collect()
}

fn configs(requests: &[PlannedRequest]) -> Vec<&CrtcConfig> {
    requests
        .iter()
        .filter_map(|request| match &request.request {
            Request::SetCrtcConfig(config) if config.mode != 0 => Some(config),
            _ => None,
        })
        .collect()
}

fn screen_size(requests: &[PlannedRequest]) -> Option<(u16, u16, u32, u32)> {
    requests.iter().find_map(|request| match request.request {
        Request::SetScreenSize {
            width,
            height,
            width_mm,
            height_mm,
        } => Some((width, height, width_mm, height_mm)),
        _ => None,
    })
}

fn plan_error((state, screen): (RandrState, ScreenInfo), layout: &ResolvedLayout) -> PlanError {
    plan(&state, &screen, layout, SizeCheck::Sound).unwrap_err()
}

use ApplyStep::{Configure, Disable, Primary, Scale as ScaleStep, ScreenSize};

// Fixtures: each layout applied to each fixture, and back.

#[test]
fn each_fixture_replans_to_nothing() {
    let rotated = layout(&[
        (
            "eDP-1",
            Some(OutputSettings {
                scale: Scale::uniform(1.5).unwrap(),
                ..settings(1920, 1080, 0, 0)
            }),
        ),
        (
            "DP-1",
            Some(OutputSettings {
                rotation: Rotation::Left,
                reflection: Reflection::X,
                ..settings(2560, 1440, 2880, 0)
            }),
        ),
    ]);
    let triple_layout = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
        ("DP-2", Some(settings(2560, 1440, 4480, 0))),
    ]);
    let single_layout = layout(&[("eDP-1", Some(settings(1920, 1080, 0, 0)))]);
    for (fixture, layout) in [
        (single(), &single_layout),
        (dual(), &dual_layout()),
        (triple(), &triple_layout),
        (rotated_scaled(), &rotated),
    ] {
        assert_eq!(run(fixture, layout), vec![]);
    }
}

#[test]
fn every_fixture_reaches_every_layout() {
    let fixtures = [single, dual, triple, rotated_scaled];
    let layouts = [
        layout(&[("eDP-1", Some(settings(1920, 1080, 0, 0)))]),
        dual_layout(),
        layout(&[
            ("eDP-1", Some(settings(1920, 1080, 0, 360))),
            ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
            ("DP-2", Some(settings(2560, 1440, 4480, 0))),
        ]),
        layout(&[
            (
                "eDP-1",
                Some(OutputSettings {
                    scale: Scale::uniform(1.5).unwrap(),
                    ..settings(1920, 1080, 0, 0)
                }),
            ),
            (
                "DP-1",
                Some(OutputSettings {
                    rotation: Rotation::Left,
                    reflection: Reflection::X,
                    ..settings(2560, 1440, 2880, 0)
                }),
            ),
        ]),
        // External monitors only, the panel off.
        layout(&[
            ("eDP-1", None),
            ("DP-1", Some(settings(2560, 1440, 0, 0))),
            (
                "DP-2",
                Some(OutputSettings {
                    rotation: Rotation::Right,
                    ..settings(2560, 1440, 2560, 0)
                }),
            ),
        ]),
    ];
    for fixture in fixtures {
        for layout in &layouts {
            run(fixture(), layout);
        }
    }
}

#[test]
fn docking_grows_the_screen_before_enabling() {
    let requests = run(single(), &dual_layout());
    assert_eq!(
        steps(&requests),
        [
            (ScreenSize, None, 0),
            (ScaleStep, Some("DP-1"), C1),
            (Configure, Some("DP-1"), C1),
            (Primary, Some("DP-1"), 0),
        ]
    );
    assert_eq!(screen_size(&requests), Some((4480, 1440, 1120, 360)));
    assert_eq!(
        *configs(&requests)[0],
        CrtcConfig {
            crtc: C1,
            x: 1920,
            y: 0,
            mode: M1440,
            rotation: ROTATE_0,
            outputs: vec![DP1],
        }
    );
    assert_eq!(
        requests.last().unwrap().request,
        Request::SetOutputPrimary { output: DP1 }
    );
}

#[test]
fn undocking_disables_before_shrinking() {
    let requests = run(
        dual(),
        &layout(&[("eDP-1", Some(settings(1920, 1080, 0, 0)))]),
    );
    assert_eq!(
        steps(&requests),
        [
            (Disable, Some("DP-1"), C1),
            (ScreenSize, None, 0),
            (Primary, None, 0),
        ]
    );
    assert_eq!(screen_size(&requests), Some((1920, 1080, 480, 270)));
    assert_eq!(
        requests.last().unwrap().request,
        Request::SetOutputPrimary { output: 0 }
    );
}

#[test]
fn triple_layout_from_single_enables_two_crtcs_after_the_resize() {
    let triple = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
        ("DP-2", Some(settings(2560, 1440, 4480, 0))),
    ]);
    let requests = run(single(), &triple);
    assert_eq!(
        steps(&requests),
        [
            (ScreenSize, None, 0),
            (ScaleStep, Some("DP-1"), C1),
            (Configure, Some("DP-1"), C1),
            (ScaleStep, Some("DP-2"), C2),
            (Configure, Some("DP-2"), C2),
            (Primary, Some("DP-1"), 0),
        ]
    );
}

#[test]
fn rotated_and_scaled_layout_sends_the_diagonal_transform() {
    let requests = run(
        single(),
        &layout(&[
            (
                "eDP-1",
                Some(OutputSettings {
                    scale: Scale::new(1.5, 1.25).unwrap(),
                    ..settings(1920, 1080, 0, 0)
                }),
            ),
            (
                "DP-1",
                Some(OutputSettings {
                    rotation: Rotation::Left,
                    reflection: Reflection::X,
                    ..settings(2560, 1440, 2880, 0)
                }),
            ),
        ]),
    );
    // The panel covers 2880x1350; DP-1, rotated, 1440x2560.
    assert_eq!(screen_size(&requests), Some((4320, 2560, 1080, 640)));
    assert!(requests.contains(&PlannedRequest {
        step: ApplyStep::Scale,
        output: Some(ConnectorName::new("eDP-1")),
        request: Request::SetCrtcTransform {
            crtc: C0,
            transform: [ONE * 3 / 2, 0, 0, 0, ONE * 5 / 4, 0, 0, 0, ONE],
            filter: Filter::bilinear(),
        },
    }));
    let rotated = configs(&requests)
        .into_iter()
        .find(|config| config.outputs == [DP1])
        .unwrap();
    assert_eq!(rotated.rotation, ROTATE_90 | REFLECT_X);
}

#[test]
fn scale_factors_belong_to_the_screen_axes_after_rotation() {
    let requests = run(
        single(),
        &layout(&[(
            "eDP-1",
            Some(OutputSettings {
                rotation: Rotation::Right,
                scale: Scale::new(2.0, 1.0).unwrap(),
                ..settings(1920, 1080, 0, 0)
            }),
        )]),
    );
    // Rotated, the panel is 1080 wide; scaled twice in x, 2160.
    assert_eq!(
        screen_size(&requests).map(|size| (size.0, size.1)),
        Some((2160, 1920))
    );
}

#[test]
fn footprint_rounds_up_to_whole_pixels() {
    // 0.8 is 52429/65536 in 16.16, a little more than 0.8: 1920 of it is 1536.006.
    let requests = run(
        single(),
        &layout(&[(
            "eDP-1",
            Some(OutputSettings {
                scale: Scale::uniform(0.8).unwrap(),
                ..settings(1920, 1080, 0, 0)
            }),
        )]),
    );
    assert_eq!(
        screen_size(&requests).map(|size| (size.0, size.1)),
        Some((1537, 865))
    );
}

#[test]
fn removing_a_scale_sends_the_identity_with_nearest_filter() {
    let requests = run(
        rotated_scaled(),
        &layout(&[("eDP-1", Some(settings(1920, 1080, 0, 0)))]),
    );
    assert!(requests.iter().any(|request| request.request
        == Request::SetCrtcTransform {
            crtc: C0,
            transform: CrtcInfo::IDENTITY,
            filter: Filter::nearest(),
        }));
}

// Ordering.

#[test]
fn moving_outputs_without_resize_needs_no_disable() {
    let requests = run(
        dual(),
        &layout(&[
            ("eDP-1", Some(settings(1920, 1080, 2560, 360))),
            ("DP-1", Some(primary(settings(2560, 1440, 0, 0)))),
        ]),
    );
    assert_eq!(
        steps(&requests),
        [
            (ScaleStep, Some("eDP-1"), C0),
            (Configure, Some("eDP-1"), C0),
            (ScaleStep, Some("DP-1"), C1),
            (Configure, Some("DP-1"), C1),
        ]
    );
}

#[test]
fn shrinking_crtc_is_changed_before_the_screen_shrinks() {
    let requests = run(
        dual(),
        &layout(&[
            ("eDP-1", Some(settings(1920, 1080, 0, 0))),
            ("DP-1", Some(primary(settings(1920, 1080, 1920, 0)))),
        ]),
    );
    assert_eq!(
        steps(&requests),
        [
            (ScaleStep, Some("DP-1"), C1),
            (Configure, Some("DP-1"), C1),
            (ScreenSize, None, 0),
        ]
    );
}

#[test]
fn crtc_that_fits_neither_screen_is_turned_off_and_back_on() {
    // DP-1 turns upright: the screen gets narrower and taller, and DP-1 fits neither the
    // old screen in its new form nor the new screen in its old form.
    let requests = run(
        dual(),
        &layout(&[
            ("eDP-1", Some(settings(1920, 1080, 0, 0))),
            (
                "DP-1",
                Some(primary(OutputSettings {
                    rotation: Rotation::Left,
                    ..settings(2560, 1440, 1920, 0)
                })),
            ),
        ]),
    );
    assert_eq!(
        steps(&requests),
        [
            (Disable, Some("DP-1"), C1),
            (ScreenSize, None, 0),
            (ScaleStep, Some("DP-1"), C1),
            (Configure, Some("DP-1"), C1),
        ]
    );
}

#[test]
fn growing_crtc_is_changed_after_the_screen_grows() {
    let requests = run(
        single(),
        &layout(&[(
            "eDP-1",
            Some(OutputSettings {
                scale: Scale::uniform(2.0).unwrap(),
                ..settings(1920, 1080, 0, 0)
            }),
        )]),
    );
    assert_eq!(
        steps(&requests),
        [
            (ScreenSize, None, 0),
            (ScaleStep, Some("eDP-1"), C0),
            (Configure, Some("eDP-1"), C0),
        ]
    );
}

#[test]
fn outputs_swapping_crtcs_in_place_break_the_cycle_with_one_disable() {
    // The panel's new rotation only C1 supports, DP-1's only C0: the two must swap. Both
    // CRTCs fit the new screen as they are, so both would change after the resize, each
    // waiting for the other to let go of its output.
    let (mut state, _) = single();
    light(
        &mut state,
        DP1,
        C1,
        M1080,
        (1920, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    state.crtcs[0].rotations = ROTATE_0 | ROTATE_90;
    state.crtcs[1].rotations = ROTATE_0 | ROTATE_180;
    state.crtcs[2].rotations = ROTATE_0;
    let requests = run(
        (state, screen(3840, 1080)),
        &layout(&[
            (
                "eDP-1",
                Some(OutputSettings {
                    rotation: Rotation::Inverted,
                    ..settings(1920, 1080, 0, 0)
                }),
            ),
            (
                "DP-1",
                Some(OutputSettings {
                    rotation: Rotation::Left,
                    ..settings(1920, 1080, 2760, 0)
                }),
            ),
        ]),
    );
    assert_eq!(
        steps(&requests),
        [
            (Disable, Some("eDP-1"), C0),
            (ScreenSize, None, 0),
            (ScaleStep, Some("eDP-1"), C1),
            (Configure, Some("eDP-1"), C1),
            (ScaleStep, Some("DP-1"), C0),
            (Configure, Some("DP-1"), C0),
        ]
    );
}

#[test]
fn crtc_changed_before_the_resize_does_not_wait_for_one_changed_after() {
    // As above, but the screen narrows: C1, still showing DP-1, does not fit it and must
    // change first; it wants the panel, which C0 would only let go after the resize.
    let (mut state, _) = single();
    light(
        &mut state,
        DP1,
        C1,
        M1080,
        (1920, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    state.crtcs[0].rotations = ROTATE_0 | ROTATE_90;
    state.crtcs[1].rotations = ROTATE_0 | ROTATE_180;
    state.crtcs[2].rotations = ROTATE_0;
    let requests = run(
        (state, screen(3840, 1080)),
        &layout(&[
            (
                "eDP-1",
                Some(OutputSettings {
                    rotation: Rotation::Inverted,
                    ..settings(1920, 1080, 0, 0)
                }),
            ),
            (
                "DP-1",
                Some(OutputSettings {
                    rotation: Rotation::Left,
                    ..settings(1920, 1080, 1920, 0)
                }),
            ),
        ]),
    );
    assert_eq!(
        steps(&requests),
        [
            (Disable, Some("eDP-1"), C0),
            (ScaleStep, Some("eDP-1"), C1),
            (Configure, Some("eDP-1"), C1),
            (ScreenSize, None, 0),
            (ScaleStep, Some("DP-1"), C0),
            (Configure, Some("DP-1"), C0),
        ]
    );
}

#[test]
fn output_moving_to_a_crtc_enabled_later_is_released_first() {
    // DP-1 can only use C1 and C2, and the panel must go to C1, which DP-1 holds: DP-1
    // moves on to C2. C1 lets DP-1 go by taking the panel before C2 takes DP-1.
    let (mut state, _) = dual();
    state.outputs[0].crtcs = vec![C1];
    state.outputs[0].crtc = 0;
    state.crtcs[0] = crtc_off(C0);
    state.outputs[1].crtcs = vec![C1, C2];
    let requests = run(
        (state, screen(4480, 1440)),
        &layout(&[
            ("eDP-1", Some(settings(1920, 1080, 0, 0))),
            ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
        ]),
    );
    assert_eq!(
        steps(&requests),
        [
            (ScaleStep, Some("eDP-1"), C1),
            (Configure, Some("eDP-1"), C1),
            (ScaleStep, Some("DP-1"), C2),
            (Configure, Some("DP-1"), C2),
        ]
    );
}

#[test]
fn disconnected_output_still_holding_a_crtc_is_turned_off() {
    let (mut state, _) = single();
    state.outputs[3].modes = vec![M1080];
    light(
        &mut state,
        HDMI,
        C2,
        M1080,
        (1920, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    let requests = run(
        (state, screen(3840, 1080)),
        &layout(&[("eDP-1", Some(settings(1920, 1080, 0, 0)))]),
    );
    assert_eq!(
        steps(&requests),
        [(Disable, Some("HDMI-1"), C2), (ScreenSize, None, 0)]
    );
}

// CRTC assignment.

#[test]
fn output_stays_on_its_crtc() {
    // The panel is on C2 although C0 is free; moving it keeps it there.
    let mut state = machine();
    light(
        &mut state,
        EDP,
        C2,
        M1080,
        (0, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    let requests = run(
        (state, screen(1920, 1080)),
        &layout(&[
            ("eDP-1", Some(settings(1920, 1080, 2560, 0))),
            ("DP-1", Some(settings(2560, 1440, 0, 0))),
        ]),
    );
    assert_eq!(
        steps(&requests),
        [
            (ScreenSize, None, 0),
            (ScaleStep, Some("DP-1"), C0),
            (Configure, Some("DP-1"), C0),
            (ScaleStep, Some("eDP-1"), C2),
            (Configure, Some("eDP-1"), C2),
        ]
    );
}

#[test]
fn only_possible_crtcs_are_used() {
    let (mut state, screen) = single();
    state.outputs[1].crtcs = vec![C2];
    let requests = run((state, screen), &dual_layout());
    assert_eq!(configs(&requests)[0].crtc, C2);
}

#[test]
fn crtc_must_support_the_rotation() {
    let (mut state, screen) = single();
    state.crtcs[1].rotations = ROTATE_0;
    let rotated = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        (
            "DP-1",
            Some(OutputSettings {
                rotation: Rotation::Inverted,
                ..settings(2560, 1440, 1920, 0)
            }),
        ),
    ]);
    let requests = run((state, screen), &rotated);
    assert_eq!(configs(&requests)[0].crtc, C2);
}

#[test]
fn mirrored_outputs_share_a_crtc_only_when_they_must() {
    let mirror = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(settings(1920, 1080, 0, 0))),
    ]);
    // Enough CRTCs: each output gets its own.
    let requests = run(single(), &mirror);
    assert_eq!(configs(&requests)[0].outputs, [DP1]);

    // One CRTC for both, and clones of each other: they share it.
    let (mut state, screen) = single();
    for output in &mut state.outputs[..2] {
        output.crtcs = vec![C0];
    }
    state.outputs[0].clones = vec![DP1];
    state.outputs[1].clones = vec![EDP];
    let requests = run((state.clone(), screen), &mirror);
    assert_eq!(configs(&requests)[0].crtc, C0);
    assert_eq!(configs(&requests)[0].outputs, [EDP, DP1]);

    // Not clones: no CRTC is left for DP-1.
    state.outputs[1].clones = vec![];
    assert_eq!(
        plan_error((state, screen), &mirror),
        PlanError::NotEnoughCrtcs(ConnectorName::new("DP-1"))
    );
}

#[test]
fn outputs_with_different_pictures_never_share() {
    let (mut state, screen) = single();
    for output in &mut state.outputs[..2] {
        output.crtcs = vec![C0];
    }
    state.outputs[0].clones = vec![DP1];
    state.outputs[1].clones = vec![EDP];
    assert_eq!(
        plan_error(
            (state, screen),
            &layout(&[
                ("eDP-1", Some(settings(1920, 1080, 0, 0))),
                ("DP-1", Some(settings(1920, 1080, 1920, 0))),
            ])
        ),
        PlanError::NotEnoughCrtcs(ConnectorName::new("DP-1"))
    );
}

#[test]
fn not_enough_crtcs_names_the_first_output_left_without_one() {
    let three = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(settings(2560, 1440, 1920, 0))),
        ("DP-2", Some(settings(2560, 1440, 4480, 0))),
    ]);
    let (mut state, screen) = single();
    state.crtcs.pop();
    for output in &mut state.outputs {
        output.crtcs.retain(|&crtc| crtc != C2);
    }
    assert_eq!(
        plan_error((state.clone(), screen), &three),
        PlanError::NotEnoughCrtcs(ConnectorName::new("DP-2"))
    );

    // DP-1 can only use the panel's CRTC; DP-2 would still find one.
    state.outputs[0].crtcs = vec![C0];
    state.outputs[1].crtcs = vec![C0];
    let error = plan_error((state, screen), &three);
    assert_eq!(error, PlanError::NotEnoughCrtcs(ConnectorName::new("DP-1")));
    assert_eq!(error.to_string(), "DP-1: not enough CRTCs");
}

#[test]
fn output_without_crtcs_is_rejected() {
    let (mut state, screen) = single();
    state.outputs[1].crtcs = vec![];
    assert_eq!(
        plan_error((state, screen), &dual_layout()),
        PlanError::NoCrtc(ConnectorName::new("DP-1"))
    );
}

#[test]
fn rotation_no_crtc_supports_is_rejected() {
    let (mut state, screen) = single();
    for crtc in &mut state.crtcs {
        crtc.rotations = ROTATE_0 | ROTATE_90;
    }
    let error = plan_error(
        (state, screen),
        &layout(&[(
            "eDP-1",
            Some(OutputSettings {
                rotation: Rotation::Left,
                reflection: Reflection::Y,
                ..settings(1920, 1080, 0, 0)
            }),
        )]),
    );
    assert_eq!(
        error,
        PlanError::RotationNotSupported {
            output: ConnectorName::new("eDP-1"),
            rotation: Rotation::Left,
            reflection: Reflection::Y,
        }
    );
    assert_eq!(
        error.to_string(),
        "eDP-1: no CRTC supports rotation left with reflection y"
    );
}

// Modes.

fn chosen_mode(state: RandrState, requested: RequestedMode) -> u32 {
    let wanted = layout(&[(
        "eDP-1",
        Some(OutputSettings {
            mode: requested,
            ..settings(0, 0, 0, 0)
        }),
    )]);
    // Everything is off in `machine`, so the panel is always configured.
    configs(&run((state, screen(1920, 1080)), &wanted))[0].mode
}

fn request(width: u32, height: u32, millihertz: Option<u32>) -> RequestedMode {
    RequestedMode {
        width,
        height,
        refresh: millihertz.and_then(RefreshRate::from_millihertz),
        interlaced: false,
    }
}

#[test]
fn mode_without_rate_takes_the_preferred_one() {
    let mut state = machine();
    state.outputs[0].modes = vec![M1080_50, M1080, M720];
    assert_eq!(chosen_mode(state, request(1920, 1080, None)), M1080_50);
}

#[test]
fn mode_without_rate_takes_the_highest_rate_when_none_is_preferred() {
    let mut state = machine();
    state.outputs[0].modes = vec![M1080_50, M1080, M720];
    state.outputs[0].num_preferred = 0;
    assert_eq!(chosen_mode(state, request(1920, 1080, None)), M1080);
}

#[test]
fn mode_with_rate_takes_that_rate() {
    assert_eq!(
        chosen_mode(machine(), request(1920, 1080, Some(50_000))),
        M1080_50
    );
}

#[test]
fn equal_mode_ids_prefer_the_preferred_then_the_lowest() {
    let mut state = machine();
    state.outputs[0].modes = vec![M720, M1080_ALT, M1080];
    assert_eq!(
        chosen_mode(state.clone(), request(1920, 1080, Some(60_000))),
        M1080
    );
    state.outputs[0].modes = vec![M1080_ALT, M1080];
    assert_eq!(
        chosen_mode(state, request(1920, 1080, Some(60_000))),
        M1080_ALT
    );
}

#[test]
fn mode_without_timings_is_chosen_only_without_a_rate() {
    let mut state = machine();
    state.outputs[0].modes = vec![VIRTUAL];
    assert_eq!(
        chosen_mode(state.clone(), request(1280, 1024, None)),
        VIRTUAL
    );
    let wanted = layout(&[(
        "eDP-1",
        Some(OutputSettings {
            mode: request(1280, 1024, Some(60_000)),
            ..settings(0, 0, 0, 0)
        }),
    )]);
    assert!(matches!(
        plan_error((state, screen(1920, 1080)), &wanted),
        PlanError::ModeNotOffered { .. }
    ));
}

#[test]
fn mode_not_offered_names_the_output() {
    let wanted = layout(&[(
        "eDP-1",
        Some(OutputSettings {
            mode: request(2560, 1440, None),
            ..settings(0, 0, 0, 0)
        }),
    )]);
    let error = plan_error(single(), &wanted);
    assert_eq!(
        error,
        PlanError::ModeNotOffered {
            output: ConnectorName::new("eDP-1"),
            mode: request(2560, 1440, None),
        }
    );
    assert_eq!(error.to_string(), "eDP-1: mode 2560x1440 not offered");

    let interlaced = RequestedMode {
        interlaced: true,
        ..request(1920, 1080, Some(60_000))
    };
    let error = plan_error(
        single(),
        &layout(&[(
            "eDP-1",
            Some(OutputSettings {
                mode: interlaced,
                ..settings(0, 0, 0, 0)
            }),
        )]),
    );
    assert_eq!(
        error.to_string(),
        "eDP-1: mode 1920x1080i at 60 Hz not offered"
    );
}

// Refusals.

#[test]
fn layout_without_enabled_output_is_rejected() {
    for wanted in [layout(&[]), layout(&[("eDP-1", None), ("DP-1", None)])] {
        assert_eq!(plan_error(dual(), &wanted), PlanError::NoEnabledOutput);
    }
    assert_eq!(
        ApplyError::from(PlanError::NoEnabledOutput),
        ApplyError::NoEnabledOutput
    );
}

#[test]
fn unknown_output_is_rejected_when_enabled_and_ignored_when_disabled() {
    let mut wanted = dual_layout();
    wanted.outputs.insert(
        ConnectorName::new("DP-9"),
        OutputConfig::Enabled(settings(1920, 1080, 0, 0)),
    );
    assert_eq!(
        plan_error(dual(), &wanted),
        PlanError::UnknownOutput(ConnectorName::new("DP-9"))
    );
    wanted
        .outputs
        .insert(ConnectorName::new("DP-9"), OutputConfig::Disabled);
    assert_eq!(run(dual(), &wanted), vec![]);
}

#[test]
fn position_outside_the_coordinate_range_is_rejected() {
    let at = |x, y| layout(&[("eDP-1", Some(settings(1920, 1080, x, y)))]);
    // Negative positions are refused by core.
    for (x, y) in [(-1, 0), (0, -120)] {
        assert_eq!(
            plan_error(single(), &at(x, y)),
            PlanError::Layout(LayoutError::NegativePosition {
                output: ConnectorName::new("eDP-1"),
                position: Position { x, y },
            })
        );
    }
    for (x, y) in [(32_768, 0), (0, 40_000)] {
        let error = plan_error(single(), &at(x, y));
        assert_eq!(
            error,
            PlanError::PositionOutOfRange {
                output: ConnectorName::new("eDP-1"),
                position: Position { x, y },
            }
        );
        assert_eq!(
            error.to_string(),
            format!("eDP-1: position {x},{y} beyond 32767")
        );
    }
}

#[test]
fn screen_beyond_the_maximum_is_rejected_without_an_output() {
    let (state, mut screen) = single();
    screen.max_width = 4096;
    let error = plan_error((state, screen), &dual_layout());
    assert_eq!(
        error,
        PlanError::ScreenTooLarge {
            width: 4480,
            height: 1440,
            max_width: 4096,
            max_height: 8192,
        }
    );
    assert_eq!(error.output(), None);
    assert_eq!(
        ApplyError::from(error),
        ApplyError::Rejected {
            output: None,
            reason: "screen 4480x1440 exceeds the maximum 4096x8192".into(),
        }
    );
}

#[test]
fn screen_is_at_least_the_minimum() {
    let (state, mut screen) = single();
    screen.min_width = 2048;
    screen.min_height = 1536;
    let requests = run(
        (state, screen),
        &layout(&[("eDP-1", Some(settings(1280, 720, 0, 0)))]),
    );
    assert_eq!(
        screen_size(&requests).map(|size| (size.0, size.1)),
        Some((2048, 1536))
    );
}

#[test]
fn several_primaries_are_rejected() {
    let error = plan_error(
        single(),
        &layout(&[
            ("eDP-1", Some(primary(settings(1920, 1080, 0, 0)))),
            ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
        ]),
    );
    // Checked by core, in connector order.
    assert_eq!(
        error,
        PlanError::Layout(LayoutError::SeveralPrimaries {
            first: ConnectorName::new("DP-1"),
            second: ConnectorName::new("eDP-1"),
        })
    );
    assert_eq!(
        ApplyError::from(error),
        ApplyError::Rejected {
            output: Some(ConnectorName::new("eDP-1")),
            reason: "DP-1 is primary too".into(),
        }
    );
}

#[test]
fn primary_changes_only_when_it_differs() {
    let requests = run(
        dual(),
        &layout(&[
            ("eDP-1", Some(primary(settings(1920, 1080, 0, 0)))),
            ("DP-1", Some(settings(2560, 1440, 1920, 0))),
        ]),
    );
    assert_eq!(steps(&requests), [(Primary, Some("eDP-1"), 0)]);
    assert_eq!(
        requests[0].request,
        Request::SetOutputPrimary { output: EDP }
    );
}

#[test]
fn inconsistent_state_is_an_error() {
    let (mut state, screen) = single();
    state.outputs[0].crtcs.push(0x99);
    assert_eq!(
        plan_error(
            (state, screen),
            &layout(&[("eDP-1", Some(settings(1920, 1080, 0, 0)))])
        ),
        PlanError::State(TranslateError::UnknownCrtc {
            output: ConnectorName::new("eDP-1"),
            crtc: 0x99,
        })
    );
}

#[test]
fn physical_size_keeps_the_dpi() {
    assert_eq!(millimetres(3840, 1920, 508), 1016);
    assert_eq!(millimetres(1366, 1920, 508), 361);
    // Unknown physical size: 96 DPI.
    assert_eq!(millimetres(1920, 1920, 0), 508);
    assert_eq!(millimetres(1920, 0, 0), 508);
    assert_eq!(millimetres(1, 1920, 1), 1);
}

#[test]
fn filter_names() {
    assert_eq!(Filter::nearest().name, b"nearest");
    assert_eq!(Filter::bilinear().name, b"bilinear");
}

// Transform support, idempotence.

#[test]
fn crtc_without_transform_support_gets_no_transform() {
    // Xvfb's CRTCs refuse every transform, the identity included.
    let (mut state, screen) = single();
    for crtc in &mut state.crtcs {
        crtc.transforms = false;
    }
    let requests = run((state.clone(), screen), &dual_layout());
    assert_eq!(
        steps(&requests),
        [
            (ScreenSize, None, 0),
            (Configure, Some("DP-1"), C1),
            (Primary, Some("DP-1"), 0),
        ]
    );

    let scaled = layout(&[(
        "eDP-1",
        Some(OutputSettings {
            scale: Scale::uniform(2.0).unwrap(),
            ..settings(1920, 1080, 0, 0)
        }),
    )]);
    let error = plan_error((state, screen), &scaled);
    assert_eq!(
        error,
        PlanError::ScaleNotSupported(ConnectorName::new("eDP-1"))
    );
    assert_eq!(error.to_string(), "eDP-1: no CRTC supports scaling");
}

#[test]
fn scaled_output_gets_a_crtc_with_transform_support() {
    let (mut state, screen) = single();
    state.crtcs[1].transforms = false;
    let requests = run(
        (state, screen),
        &layout(&[
            ("eDP-1", Some(settings(1920, 1080, 0, 0))),
            (
                "DP-1",
                Some(OutputSettings {
                    scale: Scale::uniform(1.5).unwrap(),
                    ..settings(2560, 1440, 1920, 0)
                }),
            ),
        ]),
    );
    assert_eq!(configs(&requests)[0].crtc, C2);
}

#[test]
fn equal_mode_id_shown_now_is_kept() {
    // The panel shows the higher of two ids for the same mode, neither preferred.
    let mut state = machine();
    state.outputs[0].modes = vec![M720, M1080, M1080_ALT];
    light(
        &mut state,
        EDP,
        C0,
        M1080_ALT,
        (0, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    let same = layout(&[(
        "eDP-1",
        Some(OutputSettings {
            mode: request(1920, 1080, Some(60_000)),
            ..settings(0, 0, 0, 0)
        }),
    )]);
    assert_eq!(run((state, screen(1920, 1080)), &same), vec![]);
}

#[test]
fn existing_mirror_on_one_crtc_is_left_alone() {
    // The panel and DP-1 share C0 as clones, with C1 and C2 free.
    let (mut state, screen) = single();
    state.outputs[1].crtc = C0;
    state.outputs[0].clones = vec![DP1];
    state.outputs[1].clones = vec![EDP];
    let mirror = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(settings(1920, 1080, 0, 0))),
    ]);
    assert_eq!(run((state, screen), &mirror), vec![]);
}

// Sharing a mode id, and failing fast.

/// Two monitors that list the same two ids for 1920x1080 at 60 Hz, each preferring
/// another one, both only on C0, and clones of each other.
fn clones_on_one_crtc(panel_modes: &[u32], external_modes: &[u32]) -> RandrState {
    let mut state = machine();
    state.outputs[0].modes = panel_modes.to_vec();
    state.outputs[1].modes = external_modes.to_vec();
    for output in &mut state.outputs[..2] {
        output.crtcs = vec![C0];
    }
    state.outputs[0].clones = vec![DP1];
    state.outputs[1].clones = vec![EDP];
    state
}

fn mirrored() -> ResolvedLayout {
    layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(settings(1920, 1080, 0, 0))),
    ])
}

#[test]
fn clones_share_a_mode_id_both_list() {
    // The panel prefers M1080, DP-1 M1080_ALT: they share the panel's choice.
    let state = clones_on_one_crtc(&[M1080, M1080_ALT], &[M1080_ALT, M1080]);
    let requests = run((state, screen(1920, 1080)), &mirrored());
    let configs = configs(&requests);
    assert_eq!(configs.len(), 1);
    assert_eq!(
        (configs[0].mode, &configs[0].outputs[..]),
        (M1080, &[EDP, DP1][..])
    );
}

#[test]
fn clones_fall_back_to_the_lowest_common_mode_id() {
    // The panel prefers M1080_ALT, which DP-1 does not list.
    let state = clones_on_one_crtc(&[M1080_ALT, M1080], &[M1080]);
    let requests = run((state, screen(1920, 1080)), &mirrored());
    assert_eq!(configs(&requests)[0].mode, M1080);

    // No id in common: no sharing.
    let state = clones_on_one_crtc(&[M1080_ALT], &[M1080]);
    assert_eq!(
        plan_error((state, screen(1920, 1080)), &mirrored()),
        PlanError::NotEnoughCrtcs(ConnectorName::new("DP-1"))
    );
}

/// `outputs` monitors offering 1920x1080 on `crtcs` CRTCs, each output able to use every
/// CRTC, and a layout putting them side by side.
fn wall(outputs: u32, crtcs: u32) -> (RandrState, ScreenInfo, ResolvedLayout) {
    let crtc_ids: Vec<u32> = (0..crtcs).map(|index| 0x200 + index).collect();
    let state = RandrState {
        outputs: (0..outputs)
            .map(|index| OutputInfo {
                crtcs: crtc_ids.clone(),
                ..output(0x100 + index, &format!("DP-{index}"), &[M1080])
            })
            .collect(),
        crtcs: crtc_ids.iter().map(|&id| crtc_off(id)).collect(),
        modes: modes(),
        primary: 0,
    };
    let screen = ScreenInfo {
        max_width: 32_767,
        ..screen(1920, 1080)
    };
    let names: Vec<String> = (0..outputs).map(|index| format!("DP-{index}")).collect();
    let wanted: Vec<(&str, Option<OutputSettings>)> = names
        .iter()
        .zip(0..)
        .map(|(name, index)| (name.as_str(), Some(settings(1920, 1080, index * 1920, 0))))
        .collect();
    (state, screen, layout(&wanted))
}

#[track_caller]
fn quickly<T>(work: impl FnOnce() -> T) -> T {
    let start = std::time::Instant::now();
    let result = work();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "took {:?}",
        start.elapsed()
    );
    result
}

#[test]
fn too_many_outputs_fail_at_once() {
    let (state, screen, wanted) = wall(11, 10);
    assert_eq!(
        quickly(|| plan_error((state, screen), &wanted)),
        PlanError::NotEnoughCrtcs(ConnectorName::new("DP-10"))
    );
}

#[test]
fn unshareable_outputs_plus_a_chain_of_sharers_are_refused_at_once() {
    // Nine monitors that can share with none, and three in a chain: the middle one is a
    // clone of both others, which are not clones of each other. The chain needs two CRTCs,
    // 11 in all on 10. The search must not try every way of spreading the nine over the
    // ten before it finds that out.
    let (mut state, screen, _) = wall(12, 10);
    let ids: Vec<u32> = state.outputs.iter().map(|output| output.id).collect();
    state.outputs[9].clones = vec![ids[10]];
    state.outputs[10].clones = vec![ids[9], ids[11]];
    state.outputs[11].clones = vec![ids[10]];
    let names: Vec<String> = (0..12).map(|index| format!("DP-{index}")).collect();
    let wanted: Vec<(&str, Option<OutputSettings>)> = names
        .iter()
        .zip(0..)
        .map(|(name, index)| {
            let x = index.min(9) * 1920;
            (name.as_str(), Some(settings(1920, 1080, x, 0)))
        })
        .collect();
    assert_eq!(
        quickly(|| plan_error((state, screen), &layout(&wanted))),
        PlanError::NotEnoughCrtcs(ConnectorName::new("DP-11"))
    );
}

#[test]
fn many_outputs_that_all_move_are_placed_at_once() {
    // Every output is on its own CRTC but may only use the others.
    let (mut state, screen, wanted) = wall(11, 11);
    for index in 0..11 {
        let crtc = state.crtcs[index].id;
        let id = state.outputs[index].id;
        let x = i16::try_from(index * 1920).unwrap();
        light(
            &mut state,
            id,
            crtc,
            M1080,
            (x, 0),
            ROTATE_0,
            CrtcInfo::IDENTITY,
        );
        state.outputs[index].crtcs.retain(|&other| other != crtc);
    }
    let screen = ScreenInfo {
        width: 21_120,
        ..screen
    };
    quickly(|| run((state, screen), &wanted));
}

#[test]
fn many_mirrored_clones_share_one_crtc_at_once() {
    let (mut state, screen, _) = wall(11, 10);
    let ids: Vec<u32> = state.outputs.iter().map(|output| output.id).collect();
    for output in &mut state.outputs {
        output.clones = ids.iter().copied().filter(|&id| id != output.id).collect();
    }
    let names: Vec<String> = (0..11).map(|index| format!("DP-{index}")).collect();
    let all_at_origin: Vec<(&str, Option<OutputSettings>)> = names
        .iter()
        .map(|name| (name.as_str(), Some(settings(1920, 1080, 0, 0))))
        .collect();
    let requests = quickly(|| run((state, screen), &layout(&all_at_origin)));
    let configs = configs(&requests);
    assert_eq!(configs.len(), 10);
    assert_eq!(
        configs
            .iter()
            .map(|config| config.outputs.len())
            .sum::<usize>(),
        11
    );
}

#[test]
fn last_output_needing_the_first_crtc_is_placed_at_once() {
    // Every output can use every CRTC, except the last output: it can only use the first.
    let (mut state, screen, wanted) = wall(12, 12);
    let ids: Vec<u32> = state.crtcs.iter().map(|crtc| crtc.id).collect();
    state.outputs[11].crtcs = vec![ids[0]];
    let requests = quickly(|| run((state, screen), &wanted));
    let last = configs(&requests)
        .into_iter()
        .find(|config| config.outputs == [0x10b])
        .unwrap();
    assert_eq!(last.crtc, ids[0]);
}

#[test]
fn clone_group_needing_two_crtcs_names_the_output_left_over() {
    // The panel and DP-1 could share, but have no CRTC in common, so they take both. DP-2
    // is then left without one, before HDMI-1 is.
    let mut state = machine();
    state.crtcs.pop();
    state.outputs[0].crtcs = vec![C0];
    state.outputs[1].crtcs = vec![C1];
    state.outputs[0].clones = vec![DP1];
    state.outputs[1].clones = vec![EDP];
    state.outputs[2].crtcs = vec![C0, C1];
    state.outputs[3] = OutputInfo {
        crtcs: vec![C0],
        ..output(HDMI, "HDMI-1", &[M1080])
    };
    let wanted = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-2", Some(settings(1920, 1080, 1920, 0))),
        ("HDMI-1", Some(settings(1920, 1080, 3840, 0))),
    ]);
    assert_eq!(
        plan_error((state, screen(1920, 1080)), &wanted),
        PlanError::NotEnoughCrtcs(ConnectorName::new("DP-2"))
    );
}

// The recorded dumps of `tests/fixtures`.

/// A fixture's state and the screen the dump recorded.
fn fixture(json: &str) -> (RandrState, ScreenInfo) {
    let dump = crate::dump::parse(json).unwrap();
    (dump.state, dump.screen)
}

fn laptop_only() -> (RandrState, ScreenInfo) {
    fixture(include_str!("../../tests/fixtures/laptop-only.json"))
}

fn docked_identical() -> (RandrState, ScreenInfo) {
    fixture(include_str!(
        "../../tests/fixtures/docked-identical-monitors.json"
    ))
}

fn mirrored_clones() -> (RandrState, ScreenInfo) {
    fixture(include_str!("../../tests/fixtures/mirrored-clones.json"))
}

fn desktop_rotated_scaled() -> (RandrState, ScreenInfo) {
    fixture(include_str!(
        "../../tests/fixtures/desktop-rotated-scaled.json"
    ))
}

/// What the state shows now, as a layout: every output, enabled or not.
fn current_layout(state: &RandrState) -> ResolvedLayout {
    ResolvedLayout {
        outputs: translate::outputs(state)
            .unwrap()
            .into_iter()
            .map(|output| (output.connector, output.current))
            .collect(),
    }
}

/// `layout` with `name` set to `config`.
fn with(layout: &ResolvedLayout, name: &str, config: Option<OutputSettings>) -> ResolvedLayout {
    let mut changed = layout.clone();
    changed.outputs.insert(
        ConnectorName::new(name),
        config.map_or(OutputConfig::Disabled, OutputConfig::Enabled),
    );
    changed
}

fn settings_of(layout: &ResolvedLayout, name: &str) -> OutputSettings {
    *layout.outputs[&ConnectorName::new(name)]
        .settings()
        .unwrap()
}

#[test]
fn every_recorded_fixture_plans_its_own_layout_as_nothing() {
    for fixture in [
        laptop_only(),
        docked_identical(),
        desktop_rotated_scaled(),
        mirrored_clones(),
    ] {
        let own = current_layout(&fixture.0);
        assert_eq!(run(fixture, &own), vec![]);
    }
}

#[test]
fn every_recorded_fixture_turns_each_output_off_in_turn() {
    for fixture in [laptop_only, docked_identical, desktop_rotated_scaled] {
        let own = current_layout(&fixture().0);
        let enabled: Vec<&ConnectorName> = own
            .outputs
            .iter()
            .filter(|(_, config)| config.is_enabled())
            .map(|(name, _)| name)
            .collect();
        if enabled.len() < 2 {
            continue;
        }
        for name in enabled {
            let mut off = own.clone();
            off.outputs.insert(name.clone(), OutputConfig::Disabled);
            let requests = run(fixture(), &off);
            assert_eq!(requests[0].step, Disable, "{name}");
        }
    }
}

#[test]
fn laptop_only_fixture_changes_mode_and_turns_scaled() {
    let own = current_layout(&laptop_only().0);
    let panel = settings_of(&own, "eDP-1");
    let full_hd = with(
        &own,
        "eDP-1",
        Some(OutputSettings {
            mode: request(1920, 1080, None),
            ..panel
        }),
    );
    let requests = run(laptop_only(), &full_hd);
    assert_eq!(
        steps(&requests),
        [
            (ScreenSize, None, 0),
            (ScaleStep, Some("eDP-1"), 50),
            (Configure, Some("eDP-1"), 50),
        ]
    );
    run(
        laptop_only(),
        &with(
            &own,
            "eDP-1",
            Some(OutputSettings {
                rotation: Rotation::Left,
                scale: Scale::uniform(0.8).unwrap(),
                ..panel
            }),
        ),
    );
}

#[test]
fn docked_fixture_opens_the_lid_and_rearranges() {
    let own = current_layout(&docked_identical().0);
    // The panel comes on right of both monitors, on the free CRTC.
    let lid_open = with(&own, "eDP-1", Some(settings(1366, 768, 5120, 0)));
    let requests = run(docked_identical(), &lid_open);
    assert_eq!(configs(&requests)[0].crtc, 52);

    // The two identical monitors swap places: each stays on its CRTC.
    let (left, right) = (settings_of(&own, "DP-1"), settings_of(&own, "DP-2"));
    let swapped = with(
        &with(
            &own,
            "DP-1",
            Some(OutputSettings {
                position: right.position,
                ..left
            }),
        ),
        "DP-2",
        Some(OutputSettings {
            position: left.position,
            ..right
        }),
    );
    let requests = run(docked_identical(), &swapped);
    assert_eq!(
        steps(&requests),
        [
            (ScaleStep, Some("DP-1"), 50),
            (Configure, Some("DP-1"), 50),
            (ScaleStep, Some("DP-2"), 51),
            (Configure, Some("DP-2"), 51),
        ]
    );

    // Both drop to 1920x1080: shrunk before the screen shrinks.
    let smaller = with(
        &with(
            &own,
            "DP-1",
            Some(OutputSettings {
                mode: request(1920, 1080, None),
                ..left
            }),
        ),
        "DP-2",
        Some(OutputSettings {
            mode: request(1920, 1080, None),
            position: Position { x: 1920, y: 0 },
            ..right
        }),
    );
    let requests = run(docked_identical(), &smaller);
    assert_eq!(requests.last().unwrap().step, ScreenSize);
}

#[test]
fn desktop_fixture_drops_scale_and_rotation() {
    let own = current_layout(&desktop_rotated_scaled().0);
    let uhd = settings_of(&own, "DP-0");
    let tv = settings_of(&own, "HDMI-0");
    let plain = with(
        &with(
            &own,
            "DP-0",
            Some(OutputSettings {
                scale: Scale::ONE,
                ..uhd
            }),
        ),
        "HDMI-0",
        Some(OutputSettings {
            rotation: Rotation::Normal,
            ..tv
        }),
    );
    let requests = run(desktop_rotated_scaled(), &plain);
    assert!(requests.contains(&PlannedRequest {
        step: ApplyStep::Scale,
        output: Some(ConnectorName::new("DP-0")),
        request: Request::SetCrtcTransform {
            crtc: 60,
            transform: CrtcInfo::IDENTITY,
            filter: Filter::nearest(),
        },
    }));

    // The TV moves into the space the unscaled monitor freed, upright.
    let moved = with(
        &plain,
        "HDMI-0",
        Some(OutputSettings {
            position: Position { x: 3840, y: 0 },
            rotation: Rotation::Normal,
            ..tv
        }),
    );
    run(desktop_rotated_scaled(), &moved);
}
