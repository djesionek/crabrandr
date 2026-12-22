//! Getting the screen back after an apply that was cut short, and never leaving it dark
//! (R-X11-3, R-X11-5, SPEC §7 cases 7 and 11).
//!
//! When the process that applies a layout dies between two requests, nothing is rolled
//! back: the screen shows part of the new layout, and the display system alone cannot tell
//! that an apply was under way. So whoever applies (the apply engine) writes an
//! [`ApplyRecord`], the layout before and the layout to apply, to an [`ApplyJournal`]
//! before the apply, and removes it once the outcome is known. A trial apply (R-DMN-7)
//! keeps its record until it is confirmed or reverted.
//!
//! At the next start, the outputs are queried and:
//!
//! - [`decide`] says what a leftover record means: the target is on screen, the layout
//!   before is, or neither, and the layout before is applied again. A trial that was never
//!   confirmed is always taken back.
//! - [`rescue_layout`], whatever the record says, gives the layout that switches one output
//!   on when no connected output is lit (a panel behind a closed lid does not count while
//!   an external output could be lit instead): the internal panel at its preferred mode
//!   unless its lid is closed, or else the first connected external output.
//! - [`gone_outputs_off`] gives the layout that switches off the outputs that are still
//!   enabled though disconnected (SPEC §7 case 12), when another one is lit.
//!
//! [`keeps_record`] is the one rule for when an apply's record stays after an error: when
//! the error leaves the screen in a state nobody knows.
//!
//! The decisions are pure functions over the queried [`Output`]s; [`ApplyJournal`] is the
//! file.

mod journal;

use serde::{Deserialize, Serialize};

use crate::backend::{ApplyError, BackendError};
use crate::lid::{LidReading, LidState};
use crate::model::{
    Connection, ConnectorName, Output, OutputConfig, OutputSettings, Position, ResolvedLayout,
};

pub use journal::{ApplyJournal, FORMAT_VERSION, JOURNAL_FILE, JournalError};

/// What kind of apply an [`ApplyRecord`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordKind {
    /// An apply that is kept once it succeeds.
    Apply,
    /// A trial apply, kept only once it is confirmed (R-DMN-7).
    Trial,
}

/// An apply under way: written before the apply starts, removed once its outcome is known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyRecord {
    pub kind: RecordKind,
    /// The layout the screen showed before, as queried: the last known good one.
    pub previous: ResolvedLayout,
    /// The layout being applied.
    pub target: ResolvedLayout,
}

/// What a leftover [`ApplyRecord`] means for the screen as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The screen shows the target: the apply got through. Only for
    /// [`RecordKind::Apply`].
    TargetShown,
    /// The screen shows the layout before: nothing to do.
    PreviousShown,
    /// The screen shows neither, or an unconfirmed trial: apply the layout before again.
    ReapplyPrevious,
}

/// What `record`, found at start, asks for, given the `outputs` queried now.
///
/// For an apply, the target on screen counts as done and the layout before as nothing to
/// do; anything else is a partly applied layout, and the layout before is applied again. A
/// trial was never confirmed, so only the layout before counts as done.
pub fn decide(record: &ApplyRecord, outputs: &[Output]) -> Decision {
    if record.kind == RecordKind::Apply && shows(outputs, &record.target) {
        Decision::TargetShown
    } else if shows(outputs, &record.previous) {
        Decision::PreviousShown
    } else {
        Decision::ReapplyPrevious
    }
}

/// The layout the connected `outputs` show now, as a layout to apply again later.
///
/// Disconnected outputs are left out, so applying it turns them off, as an apply does with
/// every output a layout does not list.
pub fn current_layout(outputs: &[Output]) -> ResolvedLayout {
    ResolvedLayout {
        outputs: outputs
            .iter()
            .filter(|output| output.connection == Connection::Connected)
            .map(|output| (output.connector.clone(), output.current))
            .collect(),
    }
}

/// Whether `outputs` show `layout` completely: every output the layout lists exists and is
/// configured as listed, and every other output is off. A refresh rate the layout leaves
/// open matches any rate.
pub fn shows(outputs: &[Output], layout: &ResolvedLayout) -> bool {
    let listed_exist = layout
        .outputs
        .keys()
        .all(|connector| outputs.iter().any(|output| &output.connector == connector));
    listed_exist
        && outputs.iter().all(|output| {
            let wanted = layout
                .outputs
                .get(&output.connector)
                .unwrap_or(&OutputConfig::Disabled);
            fits(&output.current, wanted)
        })
}

/// Whether an output configured as `current` shows `wanted`.
fn fits(current: &OutputConfig, wanted: &OutputConfig) -> bool {
    match (current, wanted) {
        (OutputConfig::Disabled, OutputConfig::Disabled) => true,
        (OutputConfig::Enabled(now), OutputConfig::Enabled(want)) => {
            let (have, need) = (now.mode, want.mode);
            have.width == need.width
                && have.height == need.height
                && have.interlaced == need.interlaced
                && need.refresh.is_none_or(|rate| have.refresh == Some(rate))
                && OutputSettings { mode: need, ..*now } == *want
        }
        _ => false,
    }
}

/// Whether an apply's record must stay after `error`, because the screen is now in a state
/// nobody knows: partly applied after [`ApplyError::RollbackFailed`] or a connection lost
/// during the apply (R-X11-3). After any other error nothing changed, or the layout before
/// was restored, and the record is removed.
pub fn keeps_record(error: &ApplyError) -> bool {
    match error {
        ApplyError::RollbackFailed { .. }
        | ApplyError::Backend(BackendError::ConnectionLost(_)) => true,
        ApplyError::NoEnabledOutput
        | ApplyError::Rejected { .. }
        | ApplyError::StepFailed { .. }
        | ApplyError::Backend(BackendError::Request(_)) => false,
    }
}

/// The layout that switches one output on when no connected output is lit (R-X11-5,
/// SPEC §7 case 7), or `None` when one is, or when no connected output offers a mode.
///
/// An enabled output counts as lit, except an internal panel behind a closed lid while a
/// connected external output offers a mode: nobody sees that panel, so the external output
/// is switched on and the panel off.
///
/// The output is the internal panel (R-PROF-8), unless `lid` says the lid is closed;
/// otherwise the first connected external output by connector name; a panel behind a
/// closed lid only when nothing else is connected. An unknown lid (`None`) counts as open
/// here, so a laptop without logind still gets its panel. The output gets its preferred
/// mode, or its first mode if it names none, at 0,0, unrotated, unscaled and primary.
/// Every other output stays off.
pub fn rescue_layout(outputs: &[Output], lid: Option<LidReading>) -> Option<ResolvedLayout> {
    let lid_closed = lid == Some(LidReading::Lid(LidState::Closed));
    let connected: Vec<&Output> = outputs
        .iter()
        .filter(|output| output.connection == Connection::Connected)
        .collect();
    let has_mode = |output: &Output| output.preferred_mode.is_some() || !output.modes.is_empty();
    let external_available = connected
        .iter()
        .any(|output| !output.connector.is_internal() && has_mode(output));
    let hidden =
        |output: &Output| lid_closed && external_available && output.connector.is_internal();
    if connected
        .iter()
        .any(|output| output.current.is_enabled() && !hidden(output))
    {
        return None;
    }
    let (connector, mode) = connected
        .iter()
        .filter_map(|output| {
            let mode = output
                .preferred_mode
                .or_else(|| output.modes.first().copied())?;
            Some((&output.connector, mode))
        })
        .min_by_key(|(connector, _)| {
            let rank = match (connector.is_internal(), lid_closed) {
                (true, false) => 0,
                (false, _) => 1,
                (true, true) => 2,
            };
            (rank, *connector)
        })?;
    let settings = OutputSettings {
        mode: mode.into(),
        position: Position::default(),
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary: true,
    };
    Some(ResolvedLayout {
        outputs: [(connector.clone(), OutputConfig::Enabled(settings))].into(),
    })
}

/// The layout that switches off every output that is enabled though disconnected, as X11
/// leaves the output of an unplugged monitor (SPEC §7 case 12), with the names of those
/// outputs; `None` when there is none, or when no other output is enabled ([`rescue_layout`]
/// lights one then, and turns every other output off).
///
/// The other outputs, connected or of a connection RandR cannot tell, keep what they show, moved together so that the layout starts at
/// 0,0, as an output that is gone may have been the one left of or above them. When none of
/// them is primary, the internal panel becomes primary if it is lit, or else the first lit
/// output by connector name.
pub fn gone_outputs_off(outputs: &[Output]) -> Option<(Vec<ConnectorName>, ResolvedLayout)> {
    let gone: Vec<ConnectorName> = outputs
        .iter()
        .filter(|output| {
            output.connection == Connection::Disconnected && output.current.is_enabled()
        })
        .map(|output| output.connector.clone())
        .collect();
    if gone.is_empty() {
        return None;
    }
    // An output whose connection RandR cannot tell (some drivers report a working VGA or
    // virtual output so) keeps what it shows, like a connected one.
    let mut layout = ResolvedLayout {
        outputs: outputs
            .iter()
            .filter(|output| output.connection != Connection::Disconnected)
            .map(|output| (output.connector.clone(), output.current))
            .collect(),
    };
    let lit = || {
        layout
            .outputs
            .values()
            .filter_map(OutputConfig::settings)
            .copied()
    };
    let left = lit().map(|settings| settings.position.x).min()?;
    let top = lit().map(|settings| settings.position.y).min()?;
    let has_primary = lit().any(|settings| settings.primary);
    let primary = (!has_primary)
        .then(|| {
            layout
                .outputs
                .iter()
                .filter(|(_, config)| config.is_enabled())
                .min_by_key(|(connector, _)| (!connector.is_internal(), (*connector).clone()))
                .map(|(connector, _)| connector.clone())
        })
        .flatten();
    for (connector, config) in &mut layout.outputs {
        if let OutputConfig::Enabled(settings) = config {
            settings.position.x -= left;
            settings.position.y -= top;
            if primary.as_ref() == Some(connector) {
                settings.primary = true;
            }
        }
    }
    Some((gone, layout))
}

#[cfg(test)]
mod tests;
