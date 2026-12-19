//! Plans how to apply a layout (R-X11-2, R-X11-5): the current [`RandrState`], the
//! [`ScreenInfo`] and a [`ResolvedLayout`] in, the ordered RandR requests out.
//!
//! Pure: no connection involved. Sending the requests, and restoring the previous layout
//! when one fails, is the executor's job. Every check that can be made without the server
//! is made here, so a layout the server cannot take is refused before anything changes
//! (R-X11-3).
//!
//! # Decisions
//!
//! - **Zero outputs.** A layout that enables no output is refused (R-X11-5).
//! - **Mode.** A requested mode selects, among the modes the output offers, those with its
//!   size and scan type, and its refresh rate if it names one. A request without a rate
//!   takes a mode the output prefers, else the highest rate (a mode without timings ranks
//!   lowest). Several mode ids can translate to the same core mode (same size and rate,
//!   different sync flags); then the id the output shows now wins, so an unchanged output
//!   is not set again, then the id the output lists as preferred, then the lowest id. So
//!   the choice depends only on the state, never on the order of a hash map.
//! - **Footprint.** The part of the screen an output covers is its mode, with width and
//!   height swapped for a rotation of 90° or 270°, times its scale per screen axis, rounded
//!   up to whole pixels. The scale factors belong to the screen's axes, as `xrandr
//!   --scale` sets them: the server maps the rotated mode through the client's transform
//!   into the screen, and bounds the result in the same way.
//! - **Scale.** It is sent as the diagonal of the CRTC transform, nothing else: filter
//!   `bilinear` when scaled, `nearest` when not. A transform only takes effect with the
//!   next `RRSetCrtcConfig` of the CRTC, so every configure of a CRTC that supports
//!   transforms is preceded by its transform,
//!   which also overrides a pending transform another client may have left behind.
//!   A CRTC without transform support refuses any transform, so it gets none and cannot
//!   show a scaled output.
//! - **CRTCs.** Each enabled output gets a CRTC it can use (possible CRTCs) that supports its
//!   rotation and reflection, and transforms if it is scaled. Of all assignments, the plan
//!   takes one that moves the fewest outputs off the CRTC they are on, since a move
//!   flickers, then shares the fewest CRTCs between outputs; ties go to the first in the
//!   server's CRTC order, current CRTC first.
//!   Two outputs share a CRTC only when they show the same mode id, position, rotation,
//!   reflection and scale and each lists the other as a clone.
//! - **Screen.** The new size is the bounding box of the enabled outputs, at least the
//!   screen's minimum; a larger box than the maximum is refused. The physical size keeps
//!   the current DPI per axis, or assumes 96 DPI when the current physical size is unknown.
//! - **Primary.** At most one output may be primary. A layout without one clears it.
//!
//! # Order
//!
//! The server refuses a request that would leave an enabled CRTC reaching past the edge of
//! the screen, and an output can be on one CRTC only. The plan keeps both true after every
//! request, so no step fails for ordering reasons. `cur` is the screen size before, `new`
//! the size after; a CRTC that changes is handled by the first rule that fits:
//!
//! 1. *Turned off*, or *replaced*: off first, configured in phase 3. Replaced means the
//!    CRTC stays on but neither its old configuration fits `new` nor its new one fits
//!    `cur`, so it cannot survive the resize nor be changed before it.
//! 2. *Changed after the resize*: its old configuration fits `new`, so it can stay on
//!    across the resize and be changed in phase 3.
//! 3. *Changed before the resize*: its new configuration fits `cur` (and `new`, like every
//!    new configuration), so it is changed in phase 1.
//!
//! The requests then go out as
//!
//! 1. every CRTC turned off or replaced is turned off; then every CRTC changed before the
//!    resize is configured;
//! 2. the screen size is set, if it changes;
//! 3. every CRTC changed after the resize, replaced or newly enabled is configured;
//! 4. the primary output is set or cleared, if it changes.
//!
//! *Screen size.* During phase 1 the screen is `cur`: turning off fits any screen, and a
//! CRTC changed there fits `cur` by rule 3. At the resize, the CRTCs that are on are the
//! unchanged ones (their configuration is new, so it fits `new`), those changed in phase 1
//! (new configuration) and those waiting for phase 3 (old configuration fits `new` by
//! rule 2). In phase 3 every configuration is new and the screen is `new`.
//!
//! *Outputs.* A configure takes over its outputs, which must not be on another CRTC at
//! that moment. An output leaves a CRTC when the CRTC is turned off or configured without
//! it. Turning off comes first, so only CRTCs changed in place can still hold an output
//! another CRTC wants: the configure of the holder goes first. A CRTC changed in phase 1
//! cannot wait for a holder changed in phase 3, and holders that wait for each other in a
//! cycle (two outputs swapping CRTCs) cannot be ordered: such a holder is replaced
//! instead, which releases its outputs in the first step. Each replacement removes one CRTC
//! from the in-place set, so this ends; within a phase, ties go to the server's CRTC order.

use std::fmt;

use crabrandr_core::backend::{ApplyError, ApplyStep};
use crabrandr_core::model::{
    ConnectorName, OutputConfig, OutputSettings, Position, Reflection, RequestedMode,
    ResolvedLayout, Rotation, Scale, ScaleFactor,
};
use x11rb::protocol::randr;

use crate::state::{CrtcInfo, ModeInfo, OutputInfo, RandrState, ScreenInfo};
use crate::translate::{TranslateError, core_mode};

#[cfg(test)]
mod tests;

/// One request of a plan, with the step and output a failure of it is reported for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRequest {
    pub step: ApplyStep,
    /// The output the step belongs to; `None` for the screen size, for clearing the
    /// primary output and for turning off a CRTC that drives no output.
    pub output: Option<ConnectorName>,
    pub request: Request,
}

/// A RandR request, with the values it is sent with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// `RRSetCrtcConfig`. Mode 0 with no outputs turns the CRTC off.
    SetCrtcConfig(CrtcConfig),
    /// `RRSetCrtcTransform`: the transform the next `RRSetCrtcConfig` of `crtc` puts in
    /// effect. The matrix is row by row, in 16.16 fixed point.
    SetCrtcTransform {
        crtc: u32,
        transform: [i32; 9],
        filter: Filter,
    },
    /// `RRSetScreenSize`.
    SetScreenSize {
        width: u16,
        height: u16,
        width_mm: u32,
        height_mm: u32,
    },
    /// `RRSetOutputPrimary`; output 0 clears the primary output.
    SetOutputPrimary { output: u32 },
}

/// The values of one `RRSetCrtcConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrtcConfig {
    pub crtc: u32,
    pub x: i16,
    pub y: i16,
    /// The mode id, or 0 to turn the CRTC off.
    pub mode: u32,
    /// RandR rotation and reflection bits.
    pub rotation: u16,
    /// The outputs the CRTC drives, in the server's order; empty when it is turned off.
    pub outputs: Vec<u32>,
}

/// The Render filter of a CRTC transform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    /// For the identity transform, which needs no filtering.
    Nearest,
    /// For a scaled output.
    Bilinear,
}

impl Filter {
    /// The filter name as the request carries it.
    pub fn name(self) -> &'static [u8] {
        match self {
            Self::Nearest => b"nearest",
            Self::Bilinear => b"bilinear",
        }
    }
}

/// Why a layout cannot be applied to a state. Nothing was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// The layout enables no output (R-X11-5).
    NoEnabledOutput,
    /// The layout enables an output the server does not have.
    UnknownOutput(ConnectorName),
    /// The output offers no mode that matches the request.
    ModeNotOffered {
        output: ConnectorName,
        mode: RequestedMode,
    },
    /// The output's position is negative or beyond RandR's 16-bit coordinates.
    PositionOutOfRange {
        output: ConnectorName,
        position: Position,
    },
    /// The output lists no CRTC that could drive it.
    NoCrtc(ConnectorName),
    /// None of the output's CRTCs supports the rotation and reflection.
    RotationNotSupported {
        output: ConnectorName,
        rotation: Rotation,
        reflection: Reflection,
    },
    /// The output is scaled, and none of its CRTCs supports transforms.
    ScaleNotSupported(ConnectorName),
    /// The outputs before this one, in the server's order, use up every CRTC it can use.
    NotEnoughCrtcs(ConnectorName),
    /// More than one output is primary; names the second.
    SeveralPrimaries {
        first: ConnectorName,
        second: ConnectorName,
    },
    /// The layout's bounding box exceeds the largest screen the server supports.
    ScreenTooLarge {
        width: u64,
        height: u64,
        max_width: u16,
        max_height: u16,
    },
    /// The state refers to a mode or CRTC it does not list.
    State(TranslateError),
}

impl PlanError {
    /// The output the reason belongs to, if it belongs to one.
    pub fn output(&self) -> Option<&ConnectorName> {
        match self {
            Self::UnknownOutput(output)
            | Self::ModeNotOffered { output, .. }
            | Self::PositionOutOfRange { output, .. }
            | Self::NoCrtc(output)
            | Self::RotationNotSupported { output, .. }
            | Self::ScaleNotSupported(output)
            | Self::NotEnoughCrtcs(output)
            | Self::SeveralPrimaries { second: output, .. } => Some(output),
            Self::State(TranslateError::UnknownMode { output, .. })
            | Self::State(TranslateError::UnknownCrtc { output, .. }) => Some(output),
            Self::NoEnabledOutput | Self::ScreenTooLarge { .. } => None,
        }
    }

    /// The reason, without the output it belongs to.
    pub fn reason(&self) -> String {
        match self {
            Self::NoEnabledOutput => "layout leaves no output enabled".into(),
            Self::UnknownOutput(_) => "no such output".into(),
            Self::ModeNotOffered { mode, .. } => {
                format!("mode {} not offered", describe_mode(mode))
            }
            Self::PositionOutOfRange { position, .. } => format!(
                "position {},{} outside the range 0 to {}",
                position.x,
                position.y,
                i16::MAX
            ),
            Self::NoCrtc(_) => "no CRTC can drive the output".into(),
            Self::RotationNotSupported {
                rotation,
                reflection,
                ..
            } => format!(
                "no CRTC supports rotation {} with reflection {}",
                rotation_name(*rotation),
                reflection_name(*reflection)
            ),
            Self::ScaleNotSupported(_) => "no CRTC supports scaling".into(),
            Self::NotEnoughCrtcs(_) => "not enough CRTCs".into(),
            Self::SeveralPrimaries { first, .. } => format!("{first} is primary too"),
            Self::ScreenTooLarge {
                width,
                height,
                max_width,
                max_height,
            } => format!("screen {width}x{height} exceeds the maximum {max_width}x{max_height}"),
            Self::State(TranslateError::UnknownMode { mode, .. }) => {
                format!("refers to mode {mode}, which the screen does not list")
            }
            Self::State(TranslateError::UnknownCrtc { crtc, .. }) => {
                format!("refers to CRTC {crtc}, which the screen does not list")
            }
        }
    }
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.output() {
            Some(output) => write!(f, "{output}: {}", self.reason()),
            None => f.write_str(&self.reason()),
        }
    }
}

impl std::error::Error for PlanError {}

impl From<TranslateError> for PlanError {
    fn from(error: TranslateError) -> Self {
        Self::State(error)
    }
}

impl From<PlanError> for ApplyError {
    /// [`PlanError::NoEnabledOutput`] is [`ApplyError::NoEnabledOutput`]; everything else
    /// is a rejection, naming the output when the reason belongs to one.
    fn from(error: PlanError) -> Self {
        match error {
            PlanError::NoEnabledOutput => Self::NoEnabledOutput,
            error => Self::Rejected {
                output: error.output().cloned(),
                reason: error.reason(),
            },
        }
    }
}

fn describe_mode(mode: &RequestedMode) -> String {
    let scan = if mode.interlaced { "i" } else { "" };
    match mode.refresh {
        Some(rate) => format!("{}x{}{scan} at {} Hz", mode.width, mode.height, rate.hz()),
        None => format!("{}x{}{scan}", mode.width, mode.height),
    }
}

fn rotation_name(rotation: Rotation) -> &'static str {
    match rotation {
        Rotation::Normal => "normal",
        Rotation::Left => "left",
        Rotation::Inverted => "inverted",
        Rotation::Right => "right",
    }
}

fn reflection_name(reflection: Reflection) -> &'static str {
    match reflection {
        Reflection::Normal => "normal",
        Reflection::X => "x",
        Reflection::Y => "y",
        Reflection::Xy => "xy",
    }
}

/// The requests that turn `state` on a screen of `screen` into `layout`, in the order they
/// must be sent. Empty when the state already is the layout.
///
/// Outputs the layout does not list, or lists as disabled, end up off. A disabled output
/// the server does not have is ignored; an enabled one is an error.
pub fn plan(
    state: &RandrState,
    screen: &ScreenInfo,
    layout: &ResolvedLayout,
) -> Result<Vec<PlannedRequest>, PlanError> {
    if !layout.outputs.values().any(OutputConfig::is_enabled) {
        return Err(PlanError::NoEnabledOutput);
    }
    let targets = targets(state, layout)?;
    let assignment = assign_or_explain(&targets)?;
    let wanted = crtc_targets(state, &targets, &assignment);
    let current = crtc_currents(state);

    let size = screen_size(&targets, screen)?;
    let old_size = (u64::from(screen.width), u64::from(screen.height));
    let (before, after, actions) = order(&current, &wanted, old_size, size);

    let mut requests = Vec::new();
    for (index, action) in actions.iter().enumerate() {
        if matches!(action, Action::Disable | Action::Replace) {
            requests.push(PlannedRequest {
                step: ApplyStep::Disable,
                output: current[index].as_ref().and_then(|now| now.name.clone()),
                request: Request::SetCrtcConfig(CrtcConfig {
                    crtc: state.crtcs[index].id,
                    x: 0,
                    y: 0,
                    mode: 0,
                    rotation: u16::from(randr::Rotation::ROTATE0),
                    outputs: Vec::new(),
                }),
            });
        }
    }
    for &index in &before {
        configure(&mut requests, state, &wanted, index);
    }
    if size != old_size {
        requests.push(PlannedRequest {
            step: ApplyStep::ScreenSize,
            output: None,
            request: Request::SetScreenSize {
                // `screen_size` checked both against the 16-bit maximum.
                width: u16::try_from(size.0).unwrap_or(u16::MAX),
                height: u16::try_from(size.1).unwrap_or(u16::MAX),
                width_mm: millimetres(size.0, screen.width, screen.width_mm),
                height_mm: millimetres(size.1, screen.height, screen.height_mm),
            },
        });
    }
    for &index in &after {
        configure(&mut requests, state, &wanted, index);
    }

    let primary = targets.iter().find(|target| target.primary);
    if state.primary != primary.map_or(0, |target| target.id) {
        requests.push(PlannedRequest {
            step: ApplyStep::Primary,
            output: primary.map(|target| target.name.clone()),
            request: Request::SetOutputPrimary {
                output: primary.map_or(0, |target| target.id),
            },
        });
    }
    Ok(requests)
}

/// An enabled output of the layout, checked against the state.
#[derive(Debug)]
struct Target {
    id: u32,
    name: ConnectorName,
    /// Its clones: the outputs it may share a CRTC with.
    clones: Vec<u32>,
    mode: u32,
    x: i16,
    y: i16,
    rotation: u16,
    transform: [i32; 9],
    /// Its footprint on the screen.
    width: u64,
    height: u64,
    primary: bool,
    /// The index of the CRTC showing it now, if it is on.
    current: Option<usize>,
    /// Indices of the CRTCs it can use: the current one first, then the server's order.
    candidates: Vec<usize>,
}

impl Target {
    /// Whether `other` shows exactly the same picture, so the two can share a CRTC.
    fn same_picture(&self, other: &Target) -> bool {
        (self.mode, self.x, self.y, self.rotation, self.transform)
            == (
                other.mode,
                other.x,
                other.y,
                other.rotation,
                other.transform,
            )
    }

    fn can_share_with(&self, other: &Target) -> bool {
        self.same_picture(other)
            && self.clones.contains(&other.id)
            && other.clones.contains(&self.id)
    }
}

fn output_name(info: &OutputInfo) -> ConnectorName {
    ConnectorName::new(String::from_utf8_lossy(&info.name))
}

/// The layout's enabled outputs, in the server's order.
fn targets(state: &RandrState, layout: &ResolvedLayout) -> Result<Vec<Target>, PlanError> {
    let names: Vec<ConnectorName> = state.outputs.iter().map(output_name).collect();
    if let Some((unknown, _)) = layout
        .outputs
        .iter()
        .find(|(name, config)| config.is_enabled() && !names.contains(name))
    {
        return Err(PlanError::UnknownOutput(unknown.clone()));
    }

    let mut targets: Vec<Target> = Vec::new();
    for (info, name) in state.outputs.iter().zip(names) {
        let Some(OutputConfig::Enabled(settings)) = layout.outputs.get(&name) else {
            continue;
        };
        let target = target(state, info, name, settings)?;
        if target.primary
            && let Some(first) = targets.iter().find(|other| other.primary)
        {
            return Err(PlanError::SeveralPrimaries {
                first: first.name.clone(),
                second: target.name,
            });
        }
        targets.push(target);
    }
    Ok(targets)
}

fn target(
    state: &RandrState,
    info: &OutputInfo,
    name: ConnectorName,
    settings: &OutputSettings,
) -> Result<Target, PlanError> {
    let shown = state
        .crtcs
        .iter()
        .find(|crtc| info.crtc != 0 && crtc.id == info.crtc && crtc.mode != 0)
        .map(|crtc| crtc.mode);
    let mode = select_mode(state, info, &name, &settings.mode, shown)?;
    let position_out_of_range = || PlanError::PositionOutOfRange {
        output: name.clone(),
        position: settings.position,
    };
    let x = i16::try_from(settings.position.x).map_err(|_| position_out_of_range())?;
    let y = i16::try_from(settings.position.y).map_err(|_| position_out_of_range())?;
    if x < 0 || y < 0 {
        return Err(position_out_of_range());
    }

    let rotation = rotation_bits(settings.rotation, settings.reflection);
    let (width, height) = match settings.rotation {
        Rotation::Left | Rotation::Right => (mode.height, mode.width),
        Rotation::Normal | Rotation::Inverted => (mode.width, mode.height),
    };

    let find_crtc = |id: u32| {
        state
            .crtcs
            .iter()
            .position(|crtc| crtc.id == id)
            .ok_or_else(|| TranslateError::UnknownCrtc {
                output: name.clone(),
                crtc: id,
            })
    };
    let current = match info.crtc {
        0 => None,
        id => Some(find_crtc(id)?).filter(|&index| state.crtcs[index].mode != 0),
    };
    let mut candidates = Vec::with_capacity(info.crtcs.len());
    for &id in &info.crtcs {
        candidates.push(find_crtc(id)?);
    }
    if candidates.is_empty() {
        return Err(PlanError::NoCrtc(name));
    }
    candidates.retain(|&index| state.crtcs[index].rotations & rotation == rotation);
    if candidates.is_empty() {
        return Err(PlanError::RotationNotSupported {
            output: name,
            rotation: settings.rotation,
            reflection: settings.reflection,
        });
    }
    let scaled_output = settings.scale != Scale::ONE;
    candidates.retain(|&index| state.crtcs[index].transforms || !scaled_output);
    if candidates.is_empty() {
        return Err(PlanError::ScaleNotSupported(name));
    }
    // The current CRTC first, then the server's order.
    candidates.sort_unstable_by_key(|&index| (Some(index) != current, index));
    candidates.dedup();

    Ok(Target {
        id: info.id,
        clones: info.clones.clone(),
        mode: mode.id,
        x,
        y,
        rotation,
        transform: transform(settings.scale.x, settings.scale.y),
        width: scaled(width, settings.scale.x),
        height: scaled(height, settings.scale.y),
        primary: settings.primary,
        current,
        candidates,
        name,
    })
}

/// The mode id `requested` selects among the modes `info` offers, `shown` being the one it
/// shows now; see the module docs.
fn select_mode<'a>(
    state: &'a RandrState,
    info: &OutputInfo,
    name: &ConnectorName,
    requested: &RequestedMode,
    shown: Option<u32>,
) -> Result<&'a ModeInfo, PlanError> {
    let mut best: Option<(_, &ModeInfo)> = None;
    let mut equal_to_shown = None;
    for (index, &id) in info.modes.iter().enumerate() {
        let mode = state
            .modes
            .iter()
            .find(|mode| mode.id == id)
            .ok_or_else(|| TranslateError::UnknownMode {
                output: name.clone(),
                mode: id,
            })?;
        let core = core_mode(mode);
        let matches = (core.width, core.height, core.interlaced)
            == (requested.width, requested.height, requested.interlaced)
            && requested
                .refresh
                .is_none_or(|rate| core.refresh == Some(rate));
        if !matches {
            continue;
        }
        if Some(id) == shown {
            equal_to_shown = Some((core, mode));
        }
        let preferred = index < usize::from(info.num_preferred);
        let key = (preferred, core.refresh, std::cmp::Reverse(id));
        if best.as_ref().is_none_or(|(best_key, _)| key > *best_key) {
            best = Some((key, mode));
        }
    }
    let best = best.map(|(_, mode)| match equal_to_shown {
        Some((core, shown)) if core == core_mode(mode) => shown,
        _ => mode,
    });
    best.ok_or_else(|| PlanError::ModeNotOffered {
        output: name.clone(),
        mode: *requested,
    })
}

fn rotation_bits(rotation: Rotation, reflection: Reflection) -> u16 {
    let rotation = match rotation {
        Rotation::Normal => randr::Rotation::ROTATE0,
        Rotation::Left => randr::Rotation::ROTATE90,
        Rotation::Inverted => randr::Rotation::ROTATE180,
        Rotation::Right => randr::Rotation::ROTATE270,
    };
    let reflection = match reflection {
        Reflection::Normal => 0,
        Reflection::X => u16::from(randr::Rotation::REFLECT_X),
        Reflection::Y => u16::from(randr::Rotation::REFLECT_Y),
        Reflection::Xy => u16::from(randr::Rotation::REFLECT_X | randr::Rotation::REFLECT_Y),
    };
    u16::from(rotation) | reflection
}

/// The diagonal transform of a scale. A factor always fits: [`ScaleFactor`] keeps to
/// RandR's signed 32-bit range.
fn transform(x: ScaleFactor, y: ScaleFactor) -> [i32; 9] {
    let fixed = |factor: ScaleFactor| i32::try_from(factor.to_fixed()).unwrap_or(i32::MAX);
    let one = CrtcInfo::IDENTITY[8];
    [fixed(x), 0, 0, 0, fixed(y), 0, 0, 0, one]
}

/// `pixels` times `factor`, rounded up to whole pixels.
fn scaled(pixels: u16, factor: ScaleFactor) -> u64 {
    (u64::from(pixels) * u64::from(factor.to_fixed())).div_ceil(1 << 16)
}

/// A CRTC assignment and how good it is: (outputs moved, CRTCs shared). Lower is better.
type Cost = (usize, usize);

/// The best CRTC per target, as indices into the state's CRTCs; `None` if there is none.
///
/// An exhaustive search, pruned by the best cost so far: a screen has a handful of CRTCs
/// and outputs, and without sharing at most `CRTCs! / (CRTCs - outputs)!` assignments
/// exist.
fn assign(targets: &[Target]) -> Option<Vec<usize>> {
    struct Search<'a> {
        targets: &'a [Target],
        /// Per CRTC index, the targets assigned to it so far.
        users: Vec<Vec<usize>>,
        chosen: Vec<usize>,
        best: Option<(Cost, Vec<usize>)>,
    }

    impl Search<'_> {
        fn run(&mut self, cost: Cost) {
            let next = self.chosen.len();
            let Some(target) = self.targets.get(next) else {
                self.best = Some((cost, self.chosen.clone()));
                return;
            };
            for &crtc in &target.candidates {
                let shared = match self.users[crtc].as_slice() {
                    [] => 0,
                    users
                        if users
                            .iter()
                            .all(|&user| target.can_share_with(&self.targets[user])) =>
                    {
                        1
                    }
                    _ => continue,
                };
                let moved = usize::from(target.current.is_some_and(|current| current != crtc));
                let cost = (cost.0 + moved, cost.1 + shared);
                // Keeps the first of equally good assignments.
                if self.best.as_ref().is_some_and(|(best, _)| cost >= *best) {
                    continue;
                }
                self.users[crtc].push(next);
                self.chosen.push(crtc);
                self.run(cost);
                self.chosen.pop();
                self.users[crtc].pop();
            }
        }
    }

    let crtcs = targets
        .iter()
        .flat_map(|target| target.candidates.iter().map(|&index| index + 1))
        .max()
        .unwrap_or(0);
    let mut search = Search {
        targets,
        users: vec![Vec::new(); crtcs],
        chosen: Vec::with_capacity(targets.len()),
        best: None,
    };
    search.run((0, 0));
    search.best.map(|(_, chosen)| chosen)
}

/// [`assign`], or the first output, in the server's order, that the ones before it leave
/// without a CRTC.
fn assign_or_explain(targets: &[Target]) -> Result<Vec<usize>, PlanError> {
    if let Some(assignment) = assign(targets) {
        return Ok(assignment);
    }
    let failing = (1..targets.len())
        .find(|&count| assign(&targets[..count]).is_none())
        .unwrap_or(targets.len());
    Err(PlanError::NotEnoughCrtcs(targets[failing - 1].name.clone()))
}

/// What a CRTC shows: now, or once the layout is applied.
#[derive(Debug)]
struct CrtcState {
    mode: u32,
    x: i16,
    y: i16,
    rotation: u16,
    transform: [i32; 9],
    width: u64,
    height: u64,
    /// Output ids, in the server's order.
    outputs: Vec<u32>,
    /// The first output's name, for error reports; `None` for a CRTC without outputs.
    name: Option<ConnectorName>,
}

impl CrtcState {
    /// Whether both show the same: the footprint follows from these, the name from the
    /// outputs.
    fn same_config(&self, other: &CrtcState) -> bool {
        (
            self.mode,
            self.x,
            self.y,
            self.rotation,
            self.transform,
            &self.outputs,
        ) == (
            other.mode,
            other.x,
            other.y,
            other.rotation,
            other.transform,
            &other.outputs,
        )
    }

    fn fits(&self, (width, height): (u64, u64)) -> bool {
        // RandR checks the far edges only.
        let reach = |start: i16, extent: u64| i64::from(start).saturating_add_unsigned(extent);
        reach(self.x, self.width) <= i64::try_from(width).unwrap_or(i64::MAX)
            && reach(self.y, self.height) <= i64::try_from(height).unwrap_or(i64::MAX)
    }

    /// Whether this CRTC holds an output `other` wants.
    fn holds_any_of(&self, other: &CrtcState) -> bool {
        self.outputs
            .iter()
            .any(|output| other.outputs.contains(output))
    }
}

/// Per CRTC index, what it shows once the layout is applied, or `None` for off.
fn crtc_targets(
    state: &RandrState,
    targets: &[Target],
    assignment: &[usize],
) -> Vec<Option<CrtcState>> {
    let mut wanted: Vec<Option<CrtcState>> = state.crtcs.iter().map(|_| None).collect();
    for (target, &crtc) in targets.iter().zip(assignment) {
        match &mut wanted[crtc] {
            Some(shared) => shared.outputs.push(target.id),
            slot @ None => {
                *slot = Some(CrtcState {
                    mode: target.mode,
                    x: target.x,
                    y: target.y,
                    rotation: target.rotation,
                    transform: target.transform,
                    width: target.width,
                    height: target.height,
                    outputs: vec![target.id],
                    name: Some(target.name.clone()),
                })
            }
        }
    }
    wanted
}

/// Per CRTC index, what it shows now, or `None` for off.
fn crtc_currents(state: &RandrState) -> Vec<Option<CrtcState>> {
    let mut current = Vec::with_capacity(state.crtcs.len());
    for crtc in &state.crtcs {
        if crtc.mode == 0 {
            current.push(None);
            continue;
        }
        let driven: Vec<&OutputInfo> = state
            .outputs
            .iter()
            .filter(|output| output.crtc == crtc.id)
            .collect();
        current.push(Some(CrtcState {
            mode: crtc.mode,
            x: crtc.x,
            y: crtc.y,
            rotation: crtc.rotation,
            transform: crtc.transform,
            width: crtc.width.into(),
            height: crtc.height.into(),
            outputs: driven.iter().map(|output| output.id).collect(),
            name: driven.first().map(|output| output_name(output)),
        }));
    }
    current
}

/// The screen size for `targets`: their bounding box, at least the minimum.
fn screen_size(targets: &[Target], screen: &ScreenInfo) -> Result<(u64, u64), PlanError> {
    let extent = |start: i16, extent: u64| u64::try_from(start).unwrap_or(0) + extent;
    let width = targets
        .iter()
        .map(|target| extent(target.x, target.width))
        .max()
        .unwrap_or(0);
    let height = targets
        .iter()
        .map(|target| extent(target.y, target.height))
        .max()
        .unwrap_or(0);
    if width > u64::from(screen.max_width) || height > u64::from(screen.max_height) {
        return Err(PlanError::ScreenTooLarge {
            width,
            height,
            max_width: screen.max_width,
            max_height: screen.max_height,
        });
    }
    Ok((
        width.max(screen.min_width.into()),
        height.max(screen.min_height.into()),
    ))
}

/// The physical size for `pixels`, keeping the DPI of `current_pixels` over `current_mm`,
/// or 96 DPI when either is 0. At least 1, since RandR refuses 0.
fn millimetres(pixels: u64, current_pixels: u16, current_mm: u32) -> u32 {
    let (numerator, denominator) = if current_pixels > 0 && current_mm > 0 {
        (u64::from(current_mm), u64::from(current_pixels))
    } else {
        // 25.4 mm per inch over 96 pixels per inch.
        (254, 960)
    };
    let mm = (pixels * numerator + denominator / 2) / denominator;
    u32::try_from(mm).unwrap_or(u32::MAX).max(1)
}

/// What happens to a CRTC; see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Off and stays off, or shows the same before and after.
    Keep,
    /// Turned off in the first phase.
    Disable,
    /// Configured in phase 3, after being off.
    Enable,
    /// Changed in phase 1, before the resize.
    Before,
    /// Changed in phase 3, after the resize.
    After,
    /// Turned off in phase 1 and configured in phase 3.
    Replace,
}

/// The CRTCs configured before and after the resize, each in order, and what happens to
/// each CRTC.
fn order(
    current: &[Option<CrtcState>],
    wanted: &[Option<CrtcState>],
    old_size: (u64, u64),
    new_size: (u64, u64),
) -> (Vec<usize>, Vec<usize>, Vec<Action>) {
    let mut actions: Vec<Action> = current
        .iter()
        .zip(wanted)
        .map(|pair| match pair {
            (None, None) => Action::Keep,
            (Some(_), None) => Action::Disable,
            (None, Some(_)) => Action::Enable,
            (Some(now), Some(then)) if now.same_config(then) => Action::Keep,
            (Some(now), Some(_)) if now.fits(new_size) => Action::After,
            (Some(_), Some(then)) if then.fits(old_size) => Action::Before,
            (Some(_), Some(_)) => Action::Replace,
        })
        .collect();

    loop {
        // The CRTCs changed in place that hold an output `index` wants.
        let holders = |actions: &[Action], index: usize| -> Vec<usize> {
            let Some(then) = &wanted[index] else {
                return Vec::new();
            };
            (0..current.len())
                .filter(|&other| other != index)
                .filter(|&other| matches!(actions[other], Action::Before | Action::After))
                .filter(|&other| {
                    current[other]
                        .as_ref()
                        .is_some_and(|now| now.holds_any_of(then))
                })
                .collect()
        };

        // A CRTC changed before the resize cannot wait for one changed after it.
        let late_holder = (0..current.len())
            .filter(|&index| actions[index] == Action::Before)
            .flat_map(|index| holders(&actions, index))
            .find(|&holder| actions[holder] == Action::After);
        if let Some(holder) = late_holder {
            actions[holder] = Action::Replace;
            continue;
        }

        let before_nodes: Vec<usize> = (0..current.len())
            .filter(|&index| actions[index] == Action::Before)
            .collect();
        let before = match sort(&before_nodes, |index| holders(&actions, index)) {
            Ok(sorted) => sorted,
            Err(stuck) => {
                actions[stuck] = Action::Replace;
                continue;
            }
        };
        let after_nodes: Vec<usize> = (0..current.len())
            .filter(|&index| {
                matches!(
                    actions[index],
                    Action::After | Action::Enable | Action::Replace
                )
            })
            .collect();
        let after = match sort(&after_nodes, |index| {
            let mut waits = holders(&actions, index);
            waits.retain(|&holder| actions[holder] == Action::After);
            waits
        }) {
            Ok(sorted) => sorted,
            Err(stuck) => {
                actions[stuck] = Action::Replace;
                continue;
            }
        };
        return (before, after, actions);
    }
}

/// `nodes` ordered so that each comes after the nodes `waits_for` names, ties in index
/// order. `Err` names a node on a cycle.
fn sort(nodes: &[usize], waits_for: impl Fn(usize) -> Vec<usize>) -> Result<Vec<usize>, usize> {
    let waits: Vec<Vec<usize>> = nodes.iter().map(|&node| waits_for(node)).collect();
    let mut sorted: Vec<usize> = Vec::with_capacity(nodes.len());
    let mut left: Vec<usize> = (0..nodes.len()).collect();
    let pending = |sorted: &[usize], position: usize| -> Vec<usize> {
        waits[position]
            .iter()
            .copied()
            .filter(|node| nodes.contains(node) && !sorted.contains(node))
            .collect()
    };
    while !left.is_empty() {
        match left
            .iter()
            .position(|&position| pending(&sorted, position).is_empty())
        {
            Some(ready) => sorted.push(nodes[left.remove(ready)]),
            None => {
                // Every node left waits for another left, so walking back the smallest
                // wait from any of them comes round to a node on a cycle.
                let mut seen = Vec::new();
                let mut node = nodes[left[0]];
                while !seen.contains(&node) {
                    seen.push(node);
                    let position = nodes.iter().position(|&other| other == node).unwrap_or(0);
                    node = pending(&sorted, position).into_iter().min().unwrap_or(node);
                }
                return Err(node);
            }
        }
    }
    Ok(sorted)
}

/// Sends the transform and configuration of the CRTC at `index`.
fn configure(
    requests: &mut Vec<PlannedRequest>,
    state: &RandrState,
    wanted: &[Option<CrtcState>],
    index: usize,
) {
    let Some(then) = &wanted[index] else {
        return;
    };
    let crtc = state.crtcs[index].id;
    // A CRTC without transform support refuses even the identity; it shows no scaled
    // output, so it needs none.
    if state.crtcs[index].transforms {
        let filter = if then.transform == CrtcInfo::IDENTITY {
            Filter::Nearest
        } else {
            Filter::Bilinear
        };
        requests.push(PlannedRequest {
            step: ApplyStep::Scale,
            output: then.name.clone(),
            request: Request::SetCrtcTransform {
                crtc,
                transform: then.transform,
                filter,
            },
        });
    }
    requests.push(PlannedRequest {
        step: ApplyStep::Configure,
        output: then.name.clone(),
        request: Request::SetCrtcConfig(CrtcConfig {
            crtc,
            x: then.x,
            y: then.y,
            mode: then.mode,
            rotation: then.rotation,
            outputs: then.outputs.clone(),
        }),
    });
}
