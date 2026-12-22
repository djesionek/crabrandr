//! Executes an apply plan (R-X11-2, R-X11-3): sends the requests of a [`plan`](crate::plan)
//! one by one through a [`Sender`] and, when the server refuses one, undoes the requests
//! before it in reverse.
//!
//! Generic over [`Sender`], so the rollback is tested against a scripted connection
//! without a server; [`X11Backend`](crate::X11Backend) sends through `x11rb`.
//!
//! # Contract
//!
//! [`execute`] returns
//!
//! - `Ok(())` when every request went through;
//! - [`ApplyError::StepFailed`] when a request was refused and every request before it
//!   was undone: the server is back where it started. The error names the refused
//!   request's step and output. A refusal of the first request leaves nothing to undo. When
//!   the server answered `FAILED` to a configure, the error is
//!   [retryable](ApplyError::is_retryable), and [`route`](crate::route) tries another way;
//! - [`ApplyError::RollbackFailed`] when undoing was refused too, or the connection went
//!   away while undoing; the reason for that comes after the refused step's. Undoing
//!   stops there, so the layout is partly applied. A [`Sender`] that lost its connection
//!   says so in [`SendError::ConnectionLost`], and the caller must treat the connection
//!   as gone: [`X11Backend`](crate::X11Backend) does;
//! - [`ApplyError::Backend`] with [`BackendError::ConnectionLost`] when the connection
//!   went away before any request was refused. Nothing more is sent; the layout may be
//!   partly applied.
//!
//! A refused request changes nothing: X11 requests take effect whole or not at all. So the
//! one place where a failure leaves the screen as it was without any undo is before the
//! first request. [`X11Backend::apply`](crate::X11Backend) reports every failure there
//! (grabbing the server, reading the state, planning) as [`ApplyError::Rejected`],
//! [`ApplyError::NoEnabledOutput`] or [`ApplyError::Backend`] with
//! [`BackendError::Request`], and the apply engine relies on this: after those errors
//! nothing has changed.
//!
//! # Undo
//!
//! Before it sends a request, the executor notes what the request overwrites, from the
//! state the plan was made for and the requests sent since:
//!
//! - configuring or turning off a CRTC: the CRTC's configuration before it. A CRTC that
//!   supports transforms gets its transform from before first, with the filter and filter
//!   parameters it had, since a configure puts the pending transform into effect;
//! - setting a CRTC transform: the transform pending before, or the current one with its
//!   filter when none was pending. The plan's state does not hold a transform another
//!   client left pending, so undoing replaces such a one with the current transform, as
//!   the plan does going forward;
//! - setting the screen size: the size before, in pixels and millimetres (96 DPI when the
//!   physical size was unknown, as the plan assumes);
//! - setting the primary output: the primary output before.
//!
//! Undone in reverse, the server passes back through the states it went through on the
//! way forward. The plan keeps each of them valid, with every enabled CRTC within the
//! screen and every output on one CRTC at most (see [`plan`](crate::plan)), and each undo
//! changes one CRTC, the screen size or the primary output, so it never asks for a state
//! the server refuses for ordering reasons. Undoing can still fail if the configuration
//! changed outside the plan in between, which the server grab rules out, or if the
//! hardware refuses a configuration it showed a moment ago.
//!
//! # If the process dies mid-sequence
//!
//! Nothing is rolled back when the process dies (killed, crashed, an uncaught panic)
//! between two requests. The X server ends the grab when the connection closes and keeps
//! every request it carried out: the screen shows the plan up to that request, which is
//! neither the old layout nor the new one. Depending on where the plan stopped:
//!
//! - CRTCs turned off in the first phase are still off. A CRTC replaced, or two outputs
//!   swapping CRTCs, can leave an output dark, and when every enabled CRTC was replaced,
//!   no output is on at all: a black screen, which R-X11-5 otherwise rules out. On the
//!   [gentle route](crate::plan::plan_gently) that is every output that changes but one;
//! - the screen may have its new size with CRTCs not yet configured for it;
//! - the primary output may be unset, or still the old one.
//!
//! A panic caught inside the process leaves the screen the same way, but the backend's
//! grab guard ends the grab at once. [`ApplyError::RollbackFailed`] and a lost connection
//! during the apply leave the same kind of state.
//!
//! The server alone cannot tell that an apply was cut short. The apply engine in the
//! `crabrandr` library therefore writes the queried layout before and the target layout to
//! a small record before each apply, and removes it once `apply` returned `Ok`,
//! `StepFailed`, `Rejected`, `NoEnabledOutput` or a `Request` error. At the next start, or
//! at once after `RollbackFailed`, it queries: a record whose target is on screen counts as
//! done, and unless the layout before is on screen, that one is applied again. Whatever
//! the record says, if no connected output is enabled, it enables the internal panel at
//! its preferred mode, or the first connected output if there is no panel (SPEC §7, edge
//! cases 7 and 11).

use crabrandr_core::backend::{ApplyError, ApplyStep, BackendError};
use crabrandr_core::model::ConnectorName;
use x11rb::protocol::randr;

use crate::plan::{CrtcConfig, Filter, PlannedRequest, Request, millimetres};
use crate::state::{RandrState, ScreenInfo};

#[cfg(test)]
pub(crate) mod tests;

/// Sends one RandR request and waits for the server's answer.
pub trait Sender {
    /// Sends `request`. On `Ok`, the server carried it out; on
    /// [`SendError::Refused`], it changed nothing.
    fn send(&mut self, request: &Request) -> Result<(), SendError>;
}

/// Why [`Sender::send`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// The server refused the request and changed nothing; the reason as it said it.
    Refused(String),
    /// The server answered `FAILED` to an `RRSetCrtcConfig` it found nothing wrong with, as
    /// the driver could not carry it out, and changed nothing.
    Failed,
    /// The connection to the server is gone.
    ConnectionLost(String),
}

/// The reason of [`SendError::Failed`].
pub(crate) const FAILED: &str = "the server answered FAILED";

/// Sends `plan`, made for `state` on a screen of `screen`, through `sender`, undoing the
/// requests sent so far in reverse when one is refused. See the module docs for what the
/// result means.
///
/// A plan that refers to a CRTC `state` does not list is refused with
/// [`BackendError::Request`] before anything is sent: it cannot be undone.
pub fn execute<S: Sender + ?Sized>(
    sender: &mut S,
    state: &RandrState,
    screen: &ScreenInfo,
    plan: &[PlannedRequest],
) -> Result<(), ApplyError> {
    execute_telling(sender, state, screen, plan, |_, _| ())
}

/// [`execute`] that tells `refused` which request was refused and why, before undoing the
/// others.
pub(crate) fn execute_telling<S: Sender + ?Sized>(
    sender: &mut S,
    state: &RandrState,
    screen: &ScreenInfo,
    plan: &[PlannedRequest],
    refused: impl FnOnce(&PlannedRequest, &str),
) -> Result<(), ApplyError> {
    let mut tracker = Tracker::new(state, screen);
    if let Some(crtc) = plan
        .iter()
        .filter_map(|planned| crtc_of(&planned.request))
        .find(|&crtc| tracker.crtc(crtc).is_none())
    {
        return Err(BackendError::Request(format!(
            "the plan refers to CRTC {crtc}, which the state does not list"
        ))
        .into());
    }

    // Per request sent, the requests that undo it.
    let mut undo: Vec<Vec<PlannedRequest>> = Vec::new();
    for planned in plan {
        let inverse = tracker.inverse(&planned.request);
        match sender.send(&planned.request) {
            Ok(()) => {
                tracker.record(&planned.request);
                undo.push(inverse);
            }
            Err(SendError::ConnectionLost(reason)) => {
                return Err(BackendError::ConnectionLost(reason).into());
            }
            Err(SendError::Refused(reason)) => {
                refused(planned, &reason);
                return Err(roll_back(sender, planned, reason, false, &undo));
            }
            Err(SendError::Failed) => {
                refused(planned, FAILED);
                // Only to turn something on: that may go another way, or a little later.
                let retryable = planned.step == ApplyStep::Configure;
                return Err(roll_back(sender, planned, FAILED.into(), retryable, &undo));
            }
        }
    }
    Ok(())
}

/// Undoes the requests sent before `failed` was refused for `reason`, last first, and
/// says how that went. `undo` holds, per request sent, the requests that undo it;
/// `retryable` goes into the error when the layout before is back.
fn roll_back<S: Sender + ?Sized>(
    sender: &mut S,
    failed: &PlannedRequest,
    reason: String,
    retryable: bool,
    undo: &[Vec<PlannedRequest>],
) -> ApplyError {
    for request in undo.iter().rev().flatten() {
        let why = match sender.send(&request.request) {
            Ok(()) => continue,
            Err(SendError::Refused(refused)) => refused,
            Err(SendError::Failed) => FAILED.into(),
            Err(SendError::ConnectionLost(lost)) => format!("connection lost: {lost}"),
        };
        let on = request
            .output
            .as_ref()
            .map(|output| format!(" on {output}"))
            .unwrap_or_default();
        return ApplyError::RollbackFailed {
            output: failed.output.clone(),
            step: failed.step,
            reason,
            rollback_reason: format!("undoing step '{}'{on}: {why}", request.step),
        };
    }
    ApplyError::StepFailed {
        output: failed.output.clone(),
        step: failed.step,
        reason,
        retryable,
    }
}

fn crtc_of(request: &Request) -> Option<u32> {
    match request {
        Request::SetCrtcConfig(config) => Some(config.crtc),
        Request::SetCrtcTransform { crtc, .. } => Some(*crtc),
        Request::SetScreenSize { .. } | Request::SetOutputPrimary { .. } => None,
    }
}

/// What the server holds as the requests go out, as far as they change it.
struct Tracker<'a> {
    state: &'a RandrState,
    crtcs: Vec<TrackedCrtc>,
    screen: (u16, u16, u32, u32),
    primary: u32,
}

struct TrackedCrtc {
    config: CrtcConfig,
    transforms: bool,
    /// The transform in effect, and its filter.
    transform: [i32; 9],
    filter: Filter,
    /// A transform sent since and not yet put in effect by a configure.
    pending: Option<([i32; 9], Filter)>,
}

impl<'a> Tracker<'a> {
    fn new(state: &'a RandrState, screen: &ScreenInfo) -> Self {
        let crtcs = state
            .crtcs
            .iter()
            .map(|crtc| TrackedCrtc {
                config: if crtc.mode == 0 {
                    off(crtc.id)
                } else {
                    CrtcConfig {
                        crtc: crtc.id,
                        x: crtc.x,
                        y: crtc.y,
                        mode: crtc.mode,
                        rotation: crtc.rotation,
                        outputs: state
                            .outputs
                            .iter()
                            .filter(|output| output.crtc == crtc.id)
                            .map(|output| output.id)
                            .collect(),
                    }
                },
                transforms: crtc.transforms,
                transform: crtc.transform,
                filter: Filter::of(crtc),
                pending: None,
            })
            .collect();
        // The plan sends this size for these pixels, so a resize and its undo agree.
        let physical = |pixels: u16, mm: u32| millimetres(pixels.into(), pixels, mm);
        Self {
            state,
            crtcs,
            screen: (
                screen.width,
                screen.height,
                physical(screen.width, screen.width_mm),
                physical(screen.height, screen.height_mm),
            ),
            primary: state.primary,
        }
    }

    fn crtc(&self, id: u32) -> Option<&TrackedCrtc> {
        self.crtcs.iter().find(|crtc| crtc.config.crtc == id)
    }

    fn crtc_mut(&mut self, id: u32) -> Option<&mut TrackedCrtc> {
        self.crtcs.iter_mut().find(|crtc| crtc.config.crtc == id)
    }

    fn name(&self, output: u32) -> Option<ConnectorName> {
        self.state
            .outputs
            .iter()
            .find(|info| info.id == output)
            .map(|info| ConnectorName::new(String::from_utf8_lossy(&info.name)))
    }

    /// The requests that undo `request`, in the order they are sent.
    fn inverse(&self, request: &Request) -> Vec<PlannedRequest> {
        match request {
            Request::SetCrtcConfig(config) => {
                let Some(crtc) = self.crtc(config.crtc) else {
                    return Vec::new();
                };
                let before = &crtc.config;
                let output = before.outputs.first().and_then(|&id| self.name(id));
                let mut undo = Vec::with_capacity(2);
                if crtc.transforms {
                    undo.push(PlannedRequest {
                        step: ApplyStep::Scale,
                        output: output.clone(),
                        request: Request::SetCrtcTransform {
                            crtc: before.crtc,
                            transform: crtc.transform,
                            filter: crtc.filter.clone(),
                        },
                    });
                }
                undo.push(PlannedRequest {
                    step: if before.mode == 0 {
                        ApplyStep::Disable
                    } else {
                        ApplyStep::Configure
                    },
                    output,
                    request: Request::SetCrtcConfig(before.clone()),
                });
                undo
            }
            Request::SetCrtcTransform { crtc: id, .. } => {
                let Some(crtc) = self.crtc(*id) else {
                    return Vec::new();
                };
                let (transform, filter) = crtc
                    .pending
                    .clone()
                    .unwrap_or_else(|| (crtc.transform, crtc.filter.clone()));
                vec![PlannedRequest {
                    step: ApplyStep::Scale,
                    output: crtc.config.outputs.first().and_then(|&id| self.name(id)),
                    request: Request::SetCrtcTransform {
                        crtc: *id,
                        transform,
                        filter,
                    },
                }]
            }
            Request::SetScreenSize { .. } => {
                let (width, height, width_mm, height_mm) = self.screen;
                vec![PlannedRequest {
                    step: ApplyStep::ScreenSize,
                    output: None,
                    request: Request::SetScreenSize {
                        width,
                        height,
                        width_mm,
                        height_mm,
                    },
                }]
            }
            Request::SetOutputPrimary { .. } => vec![PlannedRequest {
                step: ApplyStep::Primary,
                output: self.name(self.primary),
                request: Request::SetOutputPrimary {
                    output: self.primary,
                },
            }],
        }
    }

    /// Notes that the server carried out `request`.
    fn record(&mut self, request: &Request) {
        match request {
            Request::SetCrtcConfig(config) => {
                if let Some(crtc) = self.crtc_mut(config.crtc) {
                    if let Some((transform, filter)) = crtc.pending.take() {
                        crtc.transform = transform;
                        crtc.filter = filter;
                    }
                    crtc.config = config.clone();
                }
            }
            Request::SetCrtcTransform {
                crtc,
                transform,
                filter,
            } => {
                if let Some(crtc) = self.crtc_mut(*crtc) {
                    crtc.pending = Some((*transform, filter.clone()));
                }
            }
            &Request::SetScreenSize {
                width,
                height,
                width_mm,
                height_mm,
            } => self.screen = (width, height, width_mm, height_mm),
            &Request::SetOutputPrimary { output } => self.primary = output,
        }
    }
}

/// The configuration that turns `crtc` off, as the plan sends it.
fn off(crtc: u32) -> CrtcConfig {
    CrtcConfig {
        crtc,
        x: 0,
        y: 0,
        mode: 0,
        rotation: u16::from(randr::Rotation::ROTATE0),
        outputs: Vec::new(),
    }
}
