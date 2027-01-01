//! Plans how to apply a layout (R-X11-2, R-X11-5): the current [`RandrState`], the
//! [`ScreenInfo`] and a [`ResolvedLayout`] in, the ordered RandR requests out.
//!
//! Pure: no connection involved. Sending the requests, and restoring the previous layout
//! when one fails, is the job of [`exec`](crate::exec). Every check that can be made without the server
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
//!   Outputs share a CRTC only when they show the same position, rotation, reflection and
//!   scale, each lists the others as clones, and all list one mode id for their mode: the
//!   one the first of them chose if it is common, else the lowest common one. A bipartite
//!   matching decides first whether every output can get a CRTC at all, so a layout with
//!   too many outputs fails at once; it is exact unless outputs could share. The search for
//!   the best assignment leaves every branch in which the outputs that can share with no
//!   one no longer each find a free CRTC.
//! - **Screen.** The new size is the bounding box of the enabled outputs, at least the
//!   screen's minimum; a larger box than the maximum is refused. The physical size keeps
//!   the current DPI per axis, or assumes 96 DPI when the current physical size is unknown.
//! - **Layout.** [`ResolvedLayout::validate`] refuses what no display system takes (several
//!   primaries, negative positions); the plan adds RandR's limit of 32767 for positions.
//! - **Primary.** A layout without a primary output clears it.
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
//!    `cur`, so it cannot survive the resize nor be changed before it. On a server that
//!    counts positions twice it can be an unchanged CRTC too, see below.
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
//! *Servers that count positions twice* ([`SizeCheck::CountsTwice`]) refuse a size that fits
//! when they count a lit CRTC further than it reaches. There, what is lit at the resize must
//! also be within `new` as the server counts it ([`counted_reach`]): an unchanged CRTC that is
//! not is replaced, rule 2 asks it of the old configuration, and rule 3 of the new one. Without
//! a resize none of this applies. Each CRTC is still turned off once at most and configured
//! once at most, and those the server counts right stay lit. Where it is not known how the
//! server counts ([`SizeCheck::Unknown`]), that plan is taken only if it turns off and
//! configures no more than the ordinary one.
//!
//! *Outputs.* A configure takes over its outputs, which must not be on another CRTC at
//! that moment. An output leaves a CRTC when the CRTC is turned off or configured without
//! it. Turning off comes first, so only CRTCs changed in place can still hold an output
//! another CRTC wants: the configure of the holder goes first. A CRTC changed in phase 1
//! cannot wait for a holder changed in phase 3, and holders that wait for each other in a
//! cycle (two outputs swapping CRTCs) cannot be ordered: such a holder is replaced
//! instead, which releases its outputs in the first step. Each replacement removes one CRTC
//! from the in-place set, so this ends; within a phase, ties go to the server's CRTC order.
//!
//! # What the executor must do
//!
//! [`X11Backend::apply`](crate::X11Backend) does both:
//!
//! - Grab the server for the whole sequence, so no other client sees the intermediate
//!   states or changes the configuration between two requests.
//! - Read the current physical size for [`ScreenInfo`] from the connection setup (the
//!   root screen's size in millimetres): no RandR request returns it without making the
//!   server re-probe its outputs.

use std::collections::HashSet;
use std::fmt;

use crabrandr_core::backend::{ApplyError, ApplyStep};
use crabrandr_core::model::{
    ConnectorName, LayoutError, OutputConfig, OutputSettings, Position, Reflection, RequestedMode,
    ResolvedLayout, Rotation, Scale, ScaleFactor,
};
use x11rb::protocol::randr;

use crate::size_check::{SizeCheck, counted_reach};
use crate::state::{CrtcInfo, ModeInfo, OutputInfo, RandrState, ScreenInfo};
use crate::translate::{TranslateError, core_mode};

#[cfg(test)]
pub(crate) mod tests;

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

/// The Render filter of a CRTC transform, as the request carries it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// The filter name, such as `bilinear`; empty for none.
    pub name: Vec<u8>,
    /// Its parameters, in 16.16 fixed point.
    pub params: Vec<i32>,
}

impl Filter {
    /// `nearest`, the plan's filter for the identity transform, which needs no filtering.
    pub fn nearest() -> Self {
        Self {
            name: b"nearest".to_vec(),
            params: Vec::new(),
        }
    }

    /// `bilinear`, the plan's filter for a scaled output.
    pub fn bilinear() -> Self {
        Self {
            name: b"bilinear".to_vec(),
            params: Vec::new(),
        }
    }

    /// The filter `crtc` shows its current transform with.
    pub fn of(crtc: &CrtcInfo) -> Self {
        Self {
            name: crtc.filter.clone(),
            params: crtc.filter_params.clone(),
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
    /// The output's position is beyond RandR's 16-bit coordinates.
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
    /// The layout is invalid on any display system: several primaries, a negative
    /// position.
    Layout(LayoutError),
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
            | Self::NotEnoughCrtcs(output) => Some(output),
            Self::Layout(error) => Some(error.output()),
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
            Self::PositionOutOfRange { position, .. } => {
                format!("position {},{} beyond {}", position.x, position.y, i16::MAX)
            }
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
            Self::Layout(error) => error.reason(),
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

impl From<LayoutError> for PlanError {
    fn from(error: LayoutError) -> Self {
        Self::Layout(error)
    }
}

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
/// the server does not have is ignored; an enabled one is an error. `check` says how the
/// server checks a new screen size.
pub fn plan(
    state: &RandrState,
    screen: &ScreenInfo,
    layout: &ResolvedLayout,
    check: SizeCheck,
) -> Result<Vec<PlannedRequest>, PlanError> {
    let goal = Goal::of(state, screen, layout)?;
    Ok(suited(check, |counts_twice| {
        goal.direct(state, screen, counts_twice)
    }))
}

/// The requests `plan` makes for a server with this `check`, told whether it counts positions
/// twice.
fn suited(check: SizeCheck, plan: impl Fn(bool) -> Vec<PlannedRequest>) -> Vec<PlannedRequest> {
    match check {
        SizeCheck::Sound => plan(false),
        SizeCheck::CountsTwice => plan(true),
        SizeCheck::Unknown => {
            let (ordinary, careful) = (plan(false), plan(true));
            let (old, new) = (switches(&ordinary), switches(&careful));
            if new.0 <= old.0 && new.1 <= old.1 {
                careful
            } else {
                ordinary
            }
        }
    }
}

/// How many CRTCs `requests` turn off, and how many they configure.
fn switches(requests: &[PlannedRequest]) -> (usize, usize) {
    let count = |step| {
        requests
            .iter()
            .filter(|planned| planned.step == step)
            .count()
    };
    (count(ApplyStep::Disable), count(ApplyStep::Configure))
}

/// Another way to the same layout as [`plan`], for when the driver refused that one (R-X11-3):
/// what is to be configured never has to fit beside an old mode, which may hold the
/// bandwidth of a dock's link or a display pipe it needs.
///
/// 1. Every CRTC that changes is turned off, except one if no other output stays lit
///    (R-X11-5): one that shows the same output before and after, on the same CRTC, the
///    internal panel if there is a choice, then the new primary output, then the first in
///    the server's CRTC order. Only a layout that keeps no lit output on its CRTC leaves the
///    screen dark for a moment.
/// 2. That one is changed in place, alone. The screen is made large enough for both its
///    configurations first if the new one does not fit the old size.
/// 3. The screen gets its new size.
/// 4. The other CRTCs are configured, one after another, in the server's order.
/// 5. The primary output is set or cleared, if it changes.
///
/// Every state on the way is valid as in [`plan`]: what is lit during a resize is unchanged,
/// so it fits both sizes, or is the one of step 2, for which the screen is made to fit. No
/// output is on another CRTC when it is configured: the others are off, and the one changed
/// in place, which may give up a clone, goes first.
///
/// On a server that counts positions twice (see the module docs), a CRTC it counts past the
/// size of a resize is not lit then: an unchanged one goes the way of step 1 and 4, and one
/// that would be in the way is not the one of step 2.
pub fn plan_gently(
    state: &RandrState,
    screen: &ScreenInfo,
    layout: &ResolvedLayout,
    check: SizeCheck,
) -> Result<Vec<PlannedRequest>, PlanError> {
    let goal = Goal::of(state, screen, layout)?;
    Ok(suited(check, |counts_twice| {
        goal.gentle(state, screen, counts_twice)
    }))
}

/// The way to the same layout as [`plan`] for when the server refused a screen size (R-X11-3):
/// the order `xrandr` takes.
///
/// 1. Every CRTC that is lit is turned off, an unchanged one included, so no lit CRTC can
///    stand in the way of the resize. The screen is dark from here to step 3.
/// 2. The screen gets its new size.
/// 3. The CRTCs are configured, one after another, in the server's order.
/// 4. The primary output is set or cleared, if it changes.
///
/// A layout that keeps the screen size needs no such way: it gets that of [`plan`].
pub fn plan_dark(
    state: &RandrState,
    screen: &ScreenInfo,
    layout: &ResolvedLayout,
) -> Result<Vec<PlannedRequest>, PlanError> {
    let goal = Goal::of(state, screen, layout)?;
    if goal.size == goal.old_size {
        return plan(state, screen, layout, SizeCheck::Sound);
    }
    let mut requests = Vec::new();
    for (index, now) in goal.current.iter().enumerate() {
        if now.is_some() {
            goal.turn_off(&mut requests, state, index);
        }
    }
    requests.push(resize(screen, goal.size));
    for index in 0..goal.wanted.len() {
        configure(&mut requests, state, &goal.wanted, index);
    }
    goal.set_primary(&mut requests, state);
    Ok(requests)
}

/// A layout checked against a state: what every CRTC shows now and is to show, and the
/// screen sizes that go with it.
struct Goal {
    current: Vec<Option<CrtcState>>,
    wanted: Vec<Option<CrtcState>>,
    old_size: (u64, u64),
    size: (u64, u64),
    primary: Option<(u32, ConnectorName)>,
}

impl Goal {
    fn of(
        state: &RandrState,
        screen: &ScreenInfo,
        layout: &ResolvedLayout,
    ) -> Result<Self, PlanError> {
        if !layout.outputs.values().any(OutputConfig::is_enabled) {
            return Err(PlanError::NoEnabledOutput);
        }
        layout.validate()?;
        let targets = targets(state, layout)?;
        let assignment = assign_or_explain(&targets)?;
        Ok(Self {
            current: crtc_currents(state),
            wanted: crtc_targets(state, &targets, &assignment),
            old_size: (screen.width.into(), screen.height.into()),
            size: screen_size(&targets, screen)?,
            primary: targets
                .iter()
                .find(|target| target.primary)
                .map(|target| (target.id, target.name.clone())),
        })
    }

    /// The requests of [`plan`].
    fn direct(
        &self,
        state: &RandrState,
        screen: &ScreenInfo,
        counts_twice: bool,
    ) -> Vec<PlannedRequest> {
        let (before, after, actions) = order(
            &self.current,
            &self.wanted,
            self.old_size,
            self.size,
            |shown| self.passes(shown, counts_twice),
        );

        let mut requests = Vec::new();
        for (index, action) in actions.iter().enumerate() {
            if matches!(action, Action::Disable | Action::Replace) {
                self.turn_off(&mut requests, state, index);
            }
        }
        for &index in &before {
            configure(&mut requests, state, &self.wanted, index);
        }
        if self.size != self.old_size {
            requests.push(resize(screen, self.size));
        }
        for &index in &after {
            configure(&mut requests, state, &self.wanted, index);
        }
        self.set_primary(&mut requests, state);
        requests
    }

    /// The requests of [`plan_gently`].
    fn gentle(
        &self,
        state: &RandrState,
        screen: &ScreenInfo,
        counts_twice: bool,
    ) -> Vec<PlannedRequest> {
        let passes = |shown: &CrtcState| self.passes(shown, counts_twice);
        let changes: Vec<usize> = (0..self.current.len())
            .filter(|&index| match (&self.current[index], &self.wanted[index]) {
                (None, None) => false,
                (Some(now), Some(then)) => !now.same_config(then) || !passes(then),
                _ => true,
            })
            .collect();
        // The screen for a CRTC changed in place that does not fit the old one.
        let (width, height) = self.old_size;
        let larger = (width.max(self.size.0), height.max(self.size.1));
        let can_stay = |index: usize| {
            let (Some(now), Some(then)) = (&self.current[index], &self.wanted[index]) else {
                return false;
            };
            let first = then.fits(self.old_size) || !counts_twice || now.counted_within(larger);
            let last = passes(then) || (!then.fits(self.old_size) && larger == self.size);
            first && last
        };
        let in_place = self.kept_lit(state, &changes, can_stay);

        let mut requests = Vec::new();
        for &index in &changes {
            if self.current[index].is_some() && Some(index) != in_place {
                self.turn_off(&mut requests, state, index);
            }
        }
        let mut size = self.old_size;
        if let Some(index) = in_place {
            if let Some(then) = &self.wanted[index]
                && !then.fits(size)
            {
                size = larger;
                requests.push(resize(screen, size));
            }
            configure(&mut requests, state, &self.wanted, index);
        }
        if size != self.size {
            requests.push(resize(screen, self.size));
        }
        for &index in &changes {
            if Some(index) != in_place {
                configure(&mut requests, state, &self.wanted, index);
            }
        }
        self.set_primary(&mut requests, state);
        requests
    }

    /// Whether a CRTC that shows `shown` does not keep the server from setting the new size:
    /// there is none to set, or a server that counts positions twice counts it within.
    fn passes(&self, shown: &CrtcState, counts_twice: bool) -> bool {
        !counts_twice || self.size == self.old_size || shown.counted_within(self.size)
    }

    /// Which of the CRTCs that change (`changes`) is changed in place on the gentle route,
    /// so that an output stays lit; `None` when an unchanged one does, or none can. `can_stay`
    /// says whether the server takes the sizes on the way with a CRTC lit.
    fn kept_lit(
        &self,
        state: &RandrState,
        changes: &[usize],
        can_stay: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        // The outputs lit on this CRTC now and in the layout. A monitor that was unplugged
        // may still be on its CRTC: nobody sees it.
        let kept = |index: usize| -> Vec<u32> {
            let (Some(now), Some(then)) = (&self.current[index], &self.wanted[index]) else {
                return Vec::new();
            };
            let connected = |id: &u32| {
                state.outputs.iter().any(|output| {
                    output.id == *id
                        && output.connection != u8::from(randr::Connection::DISCONNECTED)
                })
            };
            now.outputs
                .iter()
                .copied()
                .filter(|id| then.outputs.contains(id) && connected(id))
                .collect()
        };
        if (0..self.current.len()).any(|index| !changes.contains(&index) && !kept(index).is_empty())
        {
            return None;
        }
        let internal = |id: &u32| {
            state
                .outputs
                .iter()
                .any(|output| output.id == *id && output_name(output).is_internal())
        };
        let primary = self.primary.as_ref().map(|(id, _)| *id);
        changes
            .iter()
            .copied()
            .filter(|&index| !kept(index).is_empty() && can_stay(index))
            .min_by_key(|&index| {
                let kept = kept(index);
                (
                    !kept.iter().any(internal),
                    !kept.iter().any(|&id| Some(id) == primary),
                    index,
                )
            })
    }

    /// Turns the CRTC at `index` off.
    fn turn_off(&self, requests: &mut Vec<PlannedRequest>, state: &RandrState, index: usize) {
        requests.push(PlannedRequest {
            step: ApplyStep::Disable,
            output: self.current[index]
                .as_ref()
                .and_then(|now| now.name.clone()),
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

    /// Sets or clears the primary output, if it changes.
    fn set_primary(&self, requests: &mut Vec<PlannedRequest>, state: &RandrState) {
        let output = self.primary.as_ref().map_or(0, |(id, _)| *id);
        if state.primary != output {
            requests.push(PlannedRequest {
                step: ApplyStep::Primary,
                output: self.primary.as_ref().map(|(_, name)| name.clone()),
                request: Request::SetOutputPrimary { output },
            });
        }
    }
}

/// Sets the screen to `size`, keeping the DPI `screen` has now.
fn resize(screen: &ScreenInfo, size: (u64, u64)) -> PlannedRequest {
    PlannedRequest {
        step: ApplyStep::ScreenSize,
        output: None,
        request: Request::SetScreenSize {
            // `screen_size` checked the new size against the 16-bit maximum, and the size
            // now is one the server has.
            width: u16::try_from(size.0).unwrap_or(u16::MAX),
            height: u16::try_from(size.1).unwrap_or(u16::MAX),
            width_mm: millimetres(size.0, screen.width, screen.width_mm),
            height_mm: millimetres(size.1, screen.height, screen.height_mm),
        },
    }
}

/// An enabled output of the layout, checked against the state.
#[derive(Debug)]
struct Target {
    id: u32,
    name: ConnectorName,
    /// Its clones: the outputs it may share a CRTC with.
    clones: Vec<u32>,
    mode: u32,
    /// Every mode id it lists for the same core mode as [`mode`](Self::mode), lowest
    /// first: outputs sharing a CRTC need one id they all list.
    same_modes: Vec<u32>,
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
    /// Whether `other` shows the same picture: same position, rotation, reflection and
    /// scale, and a mode id both list for their mode.
    fn same_picture(&self, other: &Target) -> bool {
        (self.x, self.y, self.rotation, self.transform)
            == (other.x, other.y, other.rotation, other.transform)
            && self
                .same_modes
                .iter()
                .any(|id| other.same_modes.contains(id))
    }

    fn can_share_with(&self, other: &Target) -> bool {
        self.same_picture(other)
            && self.clones.contains(&other.id)
            && other.clones.contains(&self.id)
    }
}

/// The mode ids every output of `group` lists for its mode, lowest first.
fn common_modes<'a>(group: impl IntoIterator<Item = &'a Target>) -> Vec<u32> {
    let mut group = group.into_iter();
    let Some(first) = group.next() else {
        return Vec::new();
    };
    let mut common = first.same_modes.clone();
    for target in group {
        common.retain(|id| target.same_modes.contains(id));
    }
    common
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
        targets.push(target(state, info, name, settings)?);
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
    // `ResolvedLayout::validate` ruled out negative positions.
    let x = i16::try_from(settings.position.x).map_err(|_| position_out_of_range())?;
    let y = i16::try_from(settings.position.y).map_err(|_| position_out_of_range())?;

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

    let chosen = core_mode(mode);
    let mut same_modes: Vec<u32> = info
        .modes
        .iter()
        .copied()
        .filter(|&id| {
            state
                .modes
                .iter()
                .find(|other| other.id == id)
                .is_some_and(|other| core_mode(other) == chosen)
        })
        .collect();
    same_modes.sort_unstable();
    same_modes.dedup();

    Ok(Target {
        id: info.id,
        clones: info.clones.clone(),
        mode: mode.id,
        same_modes,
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

pub(crate) fn rotation_bits(rotation: Rotation, reflection: Reflection) -> u16 {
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
/// A search over all assignments in the server's order, current CRTC first, so the first
/// of equally good ones wins. Two cuts keep it short: a subtree is left when the outputs
/// still to place that can share with no one do not each find a free CRTC (a matching),
/// when an equivalent position (the same targets on the CRTCs, up to which CRTC holds
/// which target that can share with no one) was searched without finding an assignment, and
/// once an assignment is found, when a lower bound on what the outputs still to place
/// will cost (those whose current CRTC is out of reach move, those beyond the free CRTCs
/// share) cannot beat it.
fn assign(targets: &[Target]) -> Option<Vec<usize>> {
    struct Search<'a> {
        targets: &'a [Target],
        /// Per target, whether it can share a CRTC with no other target.
        loner: Vec<bool>,
        /// Per CRTC index, the targets assigned to it so far.
        users: Vec<Vec<usize>>,
        chosen: Vec<usize>,
        best: Option<(Cost, Vec<usize>)>,
        /// Positions, as [`signature`](Self::signature) reads them, from which no
        /// assignment exists.
        failed: HashSet<(usize, Vec<Vec<usize>>)>,
    }

    impl Search<'_> {
        /// Whether the target at `index` can go to `crtc` next to the targets already
        /// there.
        fn can_join(&self, index: usize, crtc: usize) -> bool {
            let target = &self.targets[index];
            let users = &self.users[crtc];
            users
                .iter()
                .all(|&user| target.can_share_with(&self.targets[user]))
                && (users.is_empty()
                    || !common_modes(
                        users
                            .iter()
                            .map(|&user| &self.targets[user])
                            .chain([target]),
                    )
                    .is_empty())
        }

        /// What the targets from the next one on can tell apart about the CRTCs: per CRTC
        /// the targets on it, or a marker for a CRTC with a target that can share with
        /// none, which no later target can join, whichever it is. Two positions of equal
        /// signature leave the same assignments to the rest.
        fn signature(&self) -> Vec<Vec<usize>> {
            self.users
                .iter()
                .map(|users| {
                    if users.iter().any(|&user| self.loner[user]) {
                        vec![usize::MAX]
                    } else {
                        let mut users = users.clone();
                        users.sort_unstable();
                        users
                    }
                })
                .collect()
        }

        /// A lower bound on the cost of placing the targets from `next` on.
        fn bound(&self, next: usize) -> Cost {
            let remaining = self.targets.len() - next;
            let free = self.users.iter().filter(|users| users.is_empty()).count();
            let moved = (next..self.targets.len())
                .filter(|&index| {
                    let target = &self.targets[index];
                    target.current.is_some_and(|current| {
                        !target.candidates.contains(&current) || !self.can_join(index, current)
                    })
                })
                .count();
            (moved, remaining.saturating_sub(free))
        }

        /// Whether the targets from `next` on that can share with no one still each find a
        /// free CRTC: a quick test that cuts subtrees without any assignment.
        fn loners_fit(&self, next: usize) -> bool {
            let candidates: Vec<Vec<usize>> = (0..self.targets.len())
                .map(|index| {
                    let free = |crtc: &&usize| self.users[**crtc].is_empty();
                    match index >= next && self.loner[index] {
                        true => self.targets[index]
                            .candidates
                            .iter()
                            .filter(free)
                            .copied()
                            .collect(),
                        false => Vec::new(),
                    }
                })
                .collect();
            let loners = (next..self.targets.len()).filter(|&index| self.loner[index]);
            all_matched(loners, &candidates, self.users.len())
        }

        fn run(&mut self, cost: Cost) {
            let next = self.chosen.len();
            let Some(target) = self.targets.get(next) else {
                self.best = Some((cost, self.chosen.clone()));
                return;
            };
            if !self.loners_fit(next) {
                return;
            }
            let position = (next, self.signature());
            if self.failed.contains(&position) {
                return;
            }
            if let Some((best, _)) = &self.best {
                let bound = self.bound(next);
                if (cost.0 + bound.0, cost.1 + bound.1) >= *best {
                    return;
                }
            }
            for &crtc in &target.candidates {
                if !self.can_join(next, crtc) {
                    continue;
                }
                let shared = usize::from(!self.users[crtc].is_empty());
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
            // Without an assignment so far, no cost cut was made, so the subtree has none.
            if self.best.is_none() {
                self.failed.insert(position);
            }
        }
    }

    let loner = (0..targets.len())
        .map(|index| {
            (0..targets.len())
                .all(|other| other == index || !targets[index].can_share_with(&targets[other]))
        })
        .collect();
    let mut search = Search {
        targets,
        loner,
        users: vec![Vec::new(); crtc_count(targets)],
        chosen: Vec::with_capacity(targets.len()),
        best: None,
        failed: HashSet::new(),
    };
    search.run((0, 0));
    search.best.map(|(_, chosen)| chosen)
}

/// One more than the highest CRTC index any target can use.
fn crtc_count(targets: &[Target]) -> usize {
    targets
        .iter()
        .flat_map(|target| target.candidates.iter().map(|&index| index + 1))
        .max()
        .unwrap_or(0)
}

/// The index of the first target, in the server's order, that the ones before it leave
/// without a CRTC even if every group of outputs that could share needed one CRTC only;
/// `None` if there is none.
///
/// A bipartite matching of those groups to CRTCs, grown one target at a time along
/// augmenting paths. Without outputs that could share, every group is one output and the
/// answer is exact.
fn first_without_crtc(targets: &[Target]) -> Option<usize> {
    // Group the targets that could share a CRTC, directly or through others.
    let mut group: Vec<usize> = (0..targets.len()).collect();
    for later in 0..targets.len() {
        for earlier in 0..later {
            let (from, to) = (group[later], group[earlier]);
            if from != to && targets[later].can_share_with(&targets[earlier]) {
                group
                    .iter_mut()
                    .filter(|g| **g == from)
                    .for_each(|g| *g = to);
            }
        }
    }
    let crtcs = crtc_count(targets);
    let candidates: Vec<Vec<usize>> = (0..targets.len())
        .map(|label| {
            let mut union: Vec<usize> = (0..targets.len())
                .filter(|&index| group[index] == label)
                .flat_map(|index| targets[index].candidates.iter().copied())
                .collect();
            union.sort_unstable();
            union.dedup();
            union
        })
        .collect();

    let mut holder = vec![None; crtcs];
    let mut placed = vec![false; targets.len()];
    for (index, &label) in group.iter().enumerate() {
        if placed[label] {
            continue;
        }
        if !augment(label, &candidates, &mut holder, &mut vec![false; crtcs]) {
            return Some(index);
        }
        placed[label] = true;
    }
    None
}

/// Finds `label` a CRTC among its `candidates` along an augmenting path, moving the labels
/// already placed (`holder`, per CRTC) to other candidates of theirs where needed.
fn augment(
    label: usize,
    candidates: &[Vec<usize>],
    holder: &mut [Option<usize>],
    seen: &mut [bool],
) -> bool {
    for &crtc in &candidates[label] {
        if std::mem::replace(&mut seen[crtc], true) {
            continue;
        }
        let free = match holder[crtc] {
            None => true,
            Some(other) => augment(other, candidates, holder, seen),
        };
        if free {
            holder[crtc] = Some(label);
            return true;
        }
    }
    false
}

/// Whether `labels` can each get its own CRTC among `candidates[label]`.
fn all_matched(
    labels: impl IntoIterator<Item = usize>,
    candidates: &[Vec<usize>],
    crtcs: usize,
) -> bool {
    let mut holder = vec![None; crtcs];
    labels
        .into_iter()
        .all(|label| augment(label, candidates, &mut holder, &mut vec![false; crtcs]))
}

/// [`assign`], or the first output, in the server's order, that the ones before it leave
/// without a CRTC.
///
/// Unless outputs could share, the matching in [`first_without_crtc`] tells this exactly.
/// Otherwise a group of outputs that could share may still need several CRTCs, so the
/// matching only bounds where the outputs run out: the shortest prefix of them that has no
/// assignment, up to that bound, names the output.
fn assign_or_explain(targets: &[Target]) -> Result<Vec<usize>, PlanError> {
    let not_enough = |index: usize| PlanError::NotEnoughCrtcs(targets[index].name.clone());
    let relaxed = first_without_crtc(targets);
    let sharing = (0..targets.len())
        .any(|index| (0..index).any(|other| targets[index].can_share_with(&targets[other])));
    if !sharing && let Some(index) = relaxed {
        return Err(not_enough(index));
    }
    if relaxed.is_none()
        && let Some(assignment) = assign(targets)
    {
        return Ok(assignment);
    }
    let limit = relaxed.map_or(targets.len(), |index| index + 1);
    let count = (1..limit)
        .find(|&count| assign(&targets[..count]).is_none())
        .unwrap_or(limit);
    Err(not_enough(count - 1))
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
    /// How far a server that counts positions twice takes it to reach.
    counted: (i16, i16),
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

    /// Whether a server that counts positions twice takes it to be within a screen of that
    /// size.
    fn counted_within(&self, (width, height): (u64, u64)) -> bool {
        let within = |edge: i16, size: u64| u64::try_from(edge).is_ok_and(|edge| edge <= size);
        // An edge below 0 is within any screen.
        (self.counted.0 < 0 || within(self.counted.0, width))
            && (self.counted.1 < 0 || within(self.counted.1, height))
    }

    /// Whether this CRTC holds an output `other` wants.
    fn holds_any_of(&self, other: &CrtcState) -> bool {
        self.outputs
            .iter()
            .any(|output| other.outputs.contains(output))
    }
}

/// Per CRTC index, what it shows once the layout is applied, or `None` for off.
///
/// Outputs sharing a CRTC show the mode id the first of them chose, if they all list it,
/// else the lowest id they all list.
fn crtc_targets(
    state: &RandrState,
    targets: &[Target],
    assignment: &[usize],
) -> Vec<Option<CrtcState>> {
    let mut groups: Vec<Vec<&Target>> = state.crtcs.iter().map(|_| Vec::new()).collect();
    for (target, &crtc) in targets.iter().zip(assignment) {
        groups[crtc].push(target);
    }
    groups
        .into_iter()
        .map(|group| {
            let first = *group.first()?;
            let common = common_modes(group.iter().copied());
            let mode = if common.contains(&first.mode) {
                first.mode
            } else {
                common.first().copied().unwrap_or(first.mode)
            };
            Some(CrtcState {
                mode,
                x: first.x,
                y: first.y,
                rotation: first.rotation,
                transform: first.transform,
                width: first.width,
                height: first.height,
                counted: counted_reach(
                    state.mode_size(mode).unwrap_or_default(),
                    (first.x, first.y),
                    first.rotation,
                    &first.transform,
                ),
                outputs: group.iter().map(|target| target.id).collect(),
                name: Some(first.name.clone()),
            })
        })
        .collect()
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
            counted: counted_reach(
                state
                    .mode_size(crtc.mode)
                    .unwrap_or((crtc.width, crtc.height)),
                (crtc.x, crtc.y),
                crtc.rotation,
                &crtc.transform,
            ),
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
pub(crate) fn millimetres(pixels: u64, current_pixels: u16, current_mm: u32) -> u32 {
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
    /// Turned off in phase 1 and configured in phase 3, changed or not.
    Replace,
}

/// The CRTCs configured before and after the resize, each in order, and what happens to
/// each CRTC. `passes` says whether the server sets the new size with a CRTC lit that fits it.
fn order(
    current: &[Option<CrtcState>],
    wanted: &[Option<CrtcState>],
    old_size: (u64, u64),
    new_size: (u64, u64),
    passes: impl Fn(&CrtcState) -> bool,
) -> (Vec<usize>, Vec<usize>, Vec<Action>) {
    let mut actions: Vec<Action> = current
        .iter()
        .zip(wanted)
        .map(|pair| match pair {
            (None, None) => Action::Keep,
            (Some(_), None) => Action::Disable,
            (None, Some(_)) => Action::Enable,
            (Some(now), Some(then)) if now.same_config(then) && passes(now) => Action::Keep,
            (Some(now), Some(then)) if now.same_config(then) => Action::Replace,
            (Some(now), Some(_)) if now.fits(new_size) && passes(now) => Action::After,
            (Some(_), Some(then)) if then.fits(old_size) && passes(then) => Action::Before,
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
            Filter::nearest()
        } else {
            Filter::bilinear()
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
