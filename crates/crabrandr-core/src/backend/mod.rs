//! The seam between core and a display system (SPEC §3): [`DisplayBackend`].
//!
//! A backend reports outputs and carries out layouts; it makes no decisions. Core builds the
//! [`Setup`](crate::model::Setup) from the raw outputs a backend reports. [`fake`] holds an
//! in-memory backend for tests.

pub mod fake;

use std::{fmt, sync::mpsc::Receiver};

use crate::model::{ConnectorName, Output, ResolvedLayout};

/// A display system: query outputs, apply layouts, report changes.
///
/// The trait is object-safe and blocking, so it works as `Box<dyn DisplayBackend>` and
/// needs no async runtime. It requires `Send` so the daemon can run it on a worker thread.
pub trait DisplayBackend: Send {
    /// Every output the display system knows, connected or not, with connector name,
    /// connection state, modes, current state and raw EDID (R-X11-1).
    ///
    /// Core builds the [`Setup`](crate::model::Setup) from these afterwards.
    fn query(&self) -> Result<Vec<Output>, BackendError>;

    /// Applies `layout`. Outputs the layout does not list are turned off.
    ///
    /// All-or-nothing (R-X11-3): when a step fails, the backend restores the previous
    /// layout and reports the output and step. A layout that leaves no output enabled is
    /// rejected before anything changes (R-X11-5).
    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError>;

    /// Starts delivering change events (R-X11-4).
    ///
    /// The subscription owns its connection and feeds the channel from its own thread. A
    /// lost connection arrives as an `Err` item, after which the channel closes; it never
    /// ends in silence. Events are not debounced: that is core's job.
    fn subscribe(&self) -> Result<EventReceiver, BackendError>;
}

/// What [`DisplayBackend::subscribe`] returns.
pub type EventReceiver = Receiver<Result<BackendEvent, BackendError>>;

/// A change the display system reported. It says which output changed, not how: query
/// again for the new state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /// A monitor was plugged into this connector, or the connector appeared.
    Connected(ConnectorName),
    /// The monitor on this connector was unplugged, or the connector went away.
    Disconnected(ConnectorName),
    /// The output's configuration changed (mode, position, rotation, …).
    Changed(ConnectorName),
}

/// A failure to talk to the display system.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    /// The connection is gone; reconnecting is the only way on.
    #[error("connection to the display system lost: {0}")]
    ConnectionLost(String),
    /// A request failed while the connection stayed up.
    #[error("display system request failed: {0}")]
    Request(String),
}

/// One step of applying a layout, as reported in [`ApplyError::StepFailed`] (R-X11-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApplyStep {
    /// Turning the output off.
    Disable,
    /// Setting mode, position, rotation and reflection, including any screen resize the
    /// output needs.
    Configure,
    /// Setting the scale.
    Scale,
    /// Making the output primary.
    Primary,
}

impl fmt::Display for ApplyStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disable => "disable",
            Self::Configure => "configure",
            Self::Scale => "scale",
            Self::Primary => "set primary",
        })
    }
}

/// Why a layout was not applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    /// The layout enables no output (R-X11-5). Nothing was changed.
    #[error("layout leaves no output enabled")]
    NoEnabledOutput,
    /// The layout names a connector the display system does not have. Nothing was changed.
    #[error("no output named {0}")]
    UnknownOutput(ConnectorName),
    /// A step failed; the backend restored the previous layout (R-X11-3).
    #[error("step '{step}' failed on {output}: {reason}")]
    StepFailed {
        output: ConnectorName,
        step: ApplyStep,
        reason: String,
    },
    /// The display system could not be reached.
    #[error(transparent)]
    Backend(#[from] BackendError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trait_is_object_safe() {
        let backend: Box<dyn DisplayBackend> = Box::new(fake::FakeBackend::new([]));
        assert_eq!(backend.query(), Ok(vec![]));
    }

    #[test]
    fn step_failure_names_output_and_step() {
        let error = ApplyError::StepFailed {
            output: ConnectorName::new("DP-2"),
            step: ApplyStep::Configure,
            reason: "mode not offered".into(),
        };
        assert_eq!(
            error.to_string(),
            "step 'configure' failed on DP-2: mode not offered"
        );
    }
}
