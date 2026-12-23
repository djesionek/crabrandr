//! The seam between core and a display system (SPEC §3): [`DisplayBackend`].
//!
//! A backend reports outputs and carries out layouts; it makes no decisions. Core builds the
//! [`Setup`](crate::model::Setup) from the raw outputs a backend reports. [`fake`] holds an
//! in-memory backend for tests.

pub mod fake;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::mpsc::{Receiver, RecvError, RecvTimeoutError, TryRecvError};
use std::time::Duration;

use crate::model::{Capabilities, ConnectorName, LayoutError, Output, ResolvedLayout};

/// A connection to a display system: query outputs, apply layouts, report changes.
///
/// The trait is object-safe and blocking, so it works as `Box<dyn DisplayBackend>` and
/// needs no async runtime. It requires `Send` so the daemon can run it on a worker thread.
///
/// Once any call returned [`BackendError::ConnectionLost`], the backend is finished: every
/// later call fails with that error too. Reconnecting means creating a new backend.
///
/// To miss no change, [`subscribe`](Self::subscribe) before the first
/// [`query`](Self::query): a change between a query and a later subscription is reported
/// nowhere.
pub trait DisplayBackend: Send {
    /// Every output the display system knows, connected or not, with connector name,
    /// connection state, modes, current state and raw EDID (R-X11-1).
    ///
    /// Core builds the [`Setup`](crate::model::Setup) from these afterwards.
    fn query(&self) -> Result<Vec<Output>, BackendError>;

    /// How each output can be turned, mirrored and scaled (R-X11-1), so an editor offers
    /// only that. An output left out is one the backend cannot tell about; the default
    /// leaves out all. [`apply`](Self::apply) checks what it is given either way.
    fn capabilities(&self) -> Result<BTreeMap<ConnectorName, Capabilities>, BackendError> {
        Ok(BTreeMap::new())
    }

    /// Applies `layout`. Outputs the layout does not list are turned off.
    ///
    /// Every backend rejects, with [`ApplyError::Rejected`] and before changing anything, a
    /// layout that fails [`ResolvedLayout::validate`] (several primary outputs, a negative
    /// position): the check holds for every display system, so backends must agree on it.
    ///
    /// A backend may try more than one way to the layout within one call; the result is that
    /// of the call as a whole.
    ///
    /// All-or-nothing as far as the display system allows (R-X11-3); the error says which
    /// case happened:
    ///
    /// - [`ApplyError::NoEnabledOutput`] (R-X11-5) and [`ApplyError::Rejected`]: refused
    ///   before anything changed.
    /// - [`ApplyError::StepFailed`]: a step failed and the previous layout was restored.
    /// - [`ApplyError::RollbackFailed`]: a step failed and restoring failed too, or the
    ///   connection was lost while restoring; the screen state is unknown until the next
    ///   query. After a lost connection the backend is finished, as below.
    /// - [`ApplyError::Backend`] with [`BackendError::Request`]: a request outside the
    ///   steps failed, such as reading the current state before the first step; nothing was
    ///   changed. A request that fails during a step is reported as
    ///   [`ApplyError::StepFailed`] or [`ApplyError::RollbackFailed`] instead.
    /// - [`ApplyError::Backend`] with [`BackendError::ConnectionLost`]: the connection was
    ///   lost before any step failed; the layout may be partly applied.
    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError>;

    /// Starts delivering change events (R-X11-4).
    ///
    /// The subscription owns its connection and feeds the channel from its own thread.
    /// Delivery never ends in silence: it ends with one `Err` item, after which the channel
    /// closes. [`BackendError::ConnectionLost`] says the connection is gone;
    /// [`BackendError::Request`] says the backend can no longer tell what changed, such as
    /// when it keeps failing to read the outputs.
    ///
    /// A subscription outlives the backend that created it: dropping the backend neither
    /// ends it nor closes its channel. Dropping the [`EventReceiver`] ends it: the thread
    /// stops and the connection closes.
    ///
    /// A finished subscription is not resumed: subscribe again, on a new backend if this
    /// one lost its connection. Events are not debounced: that is core's job.
    fn subscribe(&self) -> Result<EventReceiver, BackendError>;
}

/// What [`DisplayBackend::subscribe`] returns: the receiving end of the event channel, plus
/// whatever the backend needs to keep delivering, such as its connection and thread.
///
/// Dropping it drops the receiver first and then the backend's guard, so the guard's `Drop`
/// can stop the thread and close the connection. A plain `Receiver` cannot do that: the
/// sending thread would learn that it is gone only at its next send.
pub struct EventReceiver {
    // Field order is drop order: the receiver goes before the guard.
    receiver: Receiver<Result<BackendEvent, BackendError>>,
    guard: Box<dyn Send>,
}

impl EventReceiver {
    /// Wraps `receiver`, keeping `guard` alive until the receiver is dropped. Dropping
    /// `guard` must end delivery and close the channel, also while `receiver` is still read
    /// ([`into_parts`](Self::into_parts)).
    pub fn new(
        receiver: Receiver<Result<BackendEvent, BackendError>>,
        guard: impl Send + 'static,
    ) -> Self {
        Self {
            receiver,
            guard: Box::new(guard),
        }
    }

    /// Splits it, so that one thread can block on the receiver while another holds the
    /// guard: dropping the guard ends delivery, the channel closes, and the blocked thread
    /// wakes. Nothing has to look now and then whether it should stop (R-Q-1).
    pub fn into_parts(self) -> (Receiver<Result<BackendEvent, BackendError>>, Box<dyn Send>) {
        (self.receiver, self.guard)
    }

    /// The channel the events arrive on, for iterating or selecting.
    pub fn receiver(&self) -> &Receiver<Result<BackendEvent, BackendError>> {
        &self.receiver
    }

    /// Waits for the next item. `Err(RecvError)` means delivery has ended.
    pub fn recv(&self) -> Result<Result<BackendEvent, BackendError>, RecvError> {
        self.receiver.recv()
    }

    /// The next item if one is waiting.
    pub fn try_recv(&self) -> Result<Result<BackendEvent, BackendError>, TryRecvError> {
        self.receiver.try_recv()
    }

    /// Waits at most `timeout` for the next item.
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Result<BackendEvent, BackendError>, RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }
}

impl fmt::Debug for EventReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventReceiver").finish_non_exhaustive()
    }
}

/// A change the display system reported. It says which output changed, not how: query
/// again for the new state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /// A monitor was plugged into this connector, or the connector appeared.
    Connected(ConnectorName),
    /// The monitor on this connector was unplugged, or the connector went away.
    Disconnected(ConnectorName),
    /// The output's configuration changed (mode, position, rotation, primary, …).
    Changed(ConnectorName),
}

/// A failure to talk to the display system.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    /// The connection is gone, for good: the backend that reported it stays unusable.
    #[error("connection to the display system lost: {0}")]
    ConnectionLost(String),
    /// A request failed while the connection stayed up.
    #[error("display system request failed: {0}")]
    Request(String),
}

/// One step of applying a layout, as reported in [`ApplyError::StepFailed`] and
/// [`ApplyError::RollbackFailed`] (R-X11-3).
///
/// An apply is a sequence of these. Some belong to one output, others to none: a screen
/// size change, or clearing the primary output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApplyStep {
    /// Turning an output off: for good, or for a moment so others can be reconfigured,
    /// which can hit an output that stays enabled.
    Disable,
    /// Changing the screen size. Belongs to no output.
    ScreenSize,
    /// Setting an output's scale. Comes before its [`Configure`](Self::Configure) step.
    Scale,
    /// Setting an output's mode, position, rotation and reflection.
    Configure,
    /// Making an output primary, or, with no output, clearing the primary output.
    Primary,
}

impl fmt::Display for ApplyStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disable => "disable",
            Self::ScreenSize => "screen size",
            Self::Scale => "scale",
            Self::Configure => "configure",
            Self::Primary => "primary",
        })
    }
}

/// Why a layout was not applied, and what state that left the screen in.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    /// The layout enables no output (R-X11-5). Nothing was changed.
    #[error("layout leaves no output enabled")]
    NoEnabledOutput,
    /// The display system cannot take the layout: no such output, mode not offered, not
    /// enough CRTCs, screen larger than the maximum, an invalid layout
    /// ([`LayoutError`]), … Refused before anything changed.
    #[error("layout rejected{}: {reason}", on(.output))]
    Rejected {
        /// The output the layout cannot be taken for; `None` when the reason belongs to no
        /// output, such as a screen larger than the maximum.
        output: Option<ConnectorName>,
        reason: String,
    },
    /// A step failed; the previous layout was restored (R-X11-3).
    #[error("step '{step}' failed{}: {reason}; previous layout restored", on(.output))]
    StepFailed {
        /// `None` for a step that belongs to no output.
        output: Option<ConnectorName>,
        step: ApplyStep,
        reason: String,
        /// The display system found nothing wrong with the request and still could not
        /// carry it out (RandR answers `FAILED` to a configure): the same layout may work
        /// a little later, such as once a dock is ready.
        retryable: bool,
    },
    /// A step failed and restoring the previous layout failed too, or the connection was
    /// lost while restoring. The layout may be partly applied: query to learn the screen
    /// state.
    #[error(
        "step '{step}' failed{}: {reason}; restoring the previous layout failed too: \
         {rollback_reason}",
        on(.output)
    )]
    RollbackFailed {
        /// `None` for a step that belongs to no output.
        output: Option<ConnectorName>,
        step: ApplyStep,
        reason: String,
        rollback_reason: String,
    },
    /// The display system could not be reached. After [`BackendError::Request`] nothing
    /// was changed; a [`BackendError::ConnectionLost`] during the apply may leave the
    /// layout partly applied.
    #[error(transparent)]
    Backend(#[from] BackendError),
}

impl ApplyError {
    /// Whether the same layout may work a little later: the display system could not carry
    /// out a valid request, and the layout before is back. Never for a layout refused before
    /// anything changed, a rollback that failed or a lost connection.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::StepFailed {
                retryable: true,
                ..
            }
        )
    }
}

impl From<LayoutError> for ApplyError {
    /// An invalid layout is rejected, naming the output.
    fn from(error: LayoutError) -> Self {
        Self::Rejected {
            output: Some(error.output().clone()),
            reason: error.reason(),
        }
    }
}

/// " on DP-2" for an error that belongs to an output, nothing otherwise.
fn on(output: &Option<ConnectorName>) -> String {
    output
        .as_ref()
        .map(|output| format!(" on {output}"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trait_is_object_safe() {
        let backend: Box<dyn DisplayBackend> = Box::new(fake::FakeDisplay::new([]).backend());
        assert_eq!(backend.query(), Ok(vec![]));
    }

    #[test]
    fn event_receiver_drops_the_receiver_before_the_guard() {
        /// Records whether the channel was already closed when the guard was dropped.
        struct Guard {
            sender: std::sync::mpsc::Sender<Result<BackendEvent, BackendError>>,
            closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                let closed = self
                    .sender
                    .send(Ok(BackendEvent::Changed(ConnectorName::new("DP-1"))))
                    .is_err();
                self.closed
                    .store(closed, std::sync::atomic::Ordering::Relaxed);
            }
        }

        let (sender, receiver) = std::sync::mpsc::channel();
        let closed = std::sync::Arc::default();
        let guard = Guard {
            sender: sender.clone(),
            closed: std::sync::Arc::clone(&closed),
        };
        let events = EventReceiver::new(receiver, guard);
        sender.send(Err(BackendError::Request("x".into()))).unwrap();
        assert_eq!(
            events.try_recv(),
            Ok(Err(BackendError::Request("x".into())))
        );
        drop(events);
        assert!(closed.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn step_failure_names_output_and_step() {
        let error = ApplyError::StepFailed {
            output: Some(ConnectorName::new("DP-2")),
            step: ApplyStep::Configure,
            reason: "bad match".into(),
            retryable: false,
        };
        assert_eq!(
            error.to_string(),
            "step 'configure' failed on DP-2: bad match; previous layout restored"
        );
    }

    #[test]
    fn rejection_names_the_output_it_belongs_to() {
        let for_output = ApplyError::Rejected {
            output: Some(ConnectorName::new("DP-2")),
            reason: "mode 3840x2160 not offered".into(),
        };
        assert_eq!(
            for_output.to_string(),
            "layout rejected on DP-2: mode 3840x2160 not offered"
        );
        let for_screen = ApplyError::Rejected {
            output: None,
            reason: "screen 5760x1080 exceeds the maximum 4096x4096".into(),
        };
        assert_eq!(
            for_screen.to_string(),
            "layout rejected: screen 5760x1080 exceeds the maximum 4096x4096"
        );
    }

    #[test]
    fn step_failure_without_output_names_the_step() {
        let error = ApplyError::RollbackFailed {
            output: None,
            step: ApplyStep::ScreenSize,
            reason: "too large".into(),
            rollback_reason: "bad match".into(),
        };
        assert_eq!(
            error.to_string(),
            "step 'screen size' failed: too large; restoring the previous layout failed \
             too: bad match"
        );
    }
}
