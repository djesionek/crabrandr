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
//! - [`ApplyError::RollbackFailed`] when undoing was refused too (for a refused screen size,
//!   see below), or the connection went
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
//! A driver can also refuse a screen size for reasons of its own, as some do while a CRTC
//! that was moved is lit. When that happens to an undo, the rest is undone in the order of
//! [`plan_dark`](crate::plan::plan_dark) instead: every lit CRTC is turned off, the screen gets
//! its size from before, and every CRTC that was on, and the primary output, are set as they
//! were. If the server refuses the size even then, outputs are lit again all the same, so the
//! screen does not stay dark (R-X11-5): as before the apply if that fits the size the screen
//! has, else as they were when the apply failed, or, when none was lit then, each one from before
//! that fits at 0,0. That is still a [`ApplyError::RollbackFailed`].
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
//!   [gentle route](crate::plan::plan_gently) that is every output that changes but one, on
//!   the [dark one](crate::plan::plan_dark) every output;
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
use crate::shown::{Shown, bare_reach};
use crate::state::{CrtcInfo, RandrState, ScreenInfo};

#[cfg(test)]
pub(crate) mod tests;

/// Sends one RandR request and waits for the server's answer.
pub trait Sender {
    /// Sends `request`. On `Ok`, the server carried it out; on
    /// [`SendError::Refused`], it changed nothing.
    fn send(&mut self, request: &Request) -> Result<(), SendError>;

    /// What the server has for each CRTC now, to explain a refused screen size; `None` when
    /// it cannot be read.
    fn read_back(&mut self) -> Option<Shown> {
        None
    }
}

/// A request the server refused, as [`execute_telling`] tells it.
pub(crate) struct Refusal<'a> {
    pub(crate) request: &'a PlannedRequest,
    pub(crate) reason: &'a str,
    /// Whether it was to undo an earlier one.
    pub(crate) undoing: bool,
    /// For a refused screen size: what the server has, if it could be read, and what it
    /// should have by the requests it carried out.
    pub(crate) crtcs: Option<(Option<Shown>, Vec<Expected>)>,
}

/// What a CRTC should show by the requests the server carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Expected {
    pub(crate) config: CrtcConfig,
    pub(crate) transform: [i32; 9],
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
    execute_telling(sender, state, screen, plan, |_| ())
}

/// [`execute`] that tells `tell` of a refused request before it undoes the others, and of a
/// refused undo.
pub(crate) fn execute_telling<S: Sender + ?Sized>(
    sender: &mut S,
    state: &RandrState,
    screen: &ScreenInfo,
    plan: &[PlannedRequest],
    mut tell: impl FnMut(&Refusal<'_>),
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
                tell(&tracker.refusal(sender, planned, &reason, false));
                let failed = Failed {
                    planned,
                    reason,
                    retryable: false,
                };
                return Err(roll_back(sender, failed, &undo, tracker, screen, tell));
            }
            Err(SendError::Failed) => {
                tell(&tracker.refusal(sender, planned, FAILED, false));
                // Only to turn something on: that may go another way, or a little later.
                let failed = Failed {
                    planned,
                    reason: FAILED.into(),
                    retryable: planned.step == ApplyStep::Configure,
                };
                return Err(roll_back(sender, failed, &undo, tracker, screen, tell));
            }
        }
    }
    Ok(())
}

/// The request that ended an apply.
struct Failed<'a> {
    planned: &'a PlannedRequest,
    reason: String,
    /// Goes into the error when the layout before is back.
    retryable: bool,
}

/// Undoes the requests sent before `failed` was refused, last first, and says how that went.
/// `undo` holds, per request sent, the requests that undo it, `tracker` what the server has
/// now, `screen` the screen before the apply.
fn roll_back<S: Sender + ?Sized>(
    sender: &mut S,
    failed: Failed<'_>,
    undo: &[Vec<PlannedRequest>],
    mut tracker: Tracker<'_>,
    screen: &ScreenInfo,
    mut tell: impl FnMut(&Refusal<'_>),
) -> ApplyError {
    let Failed {
        planned: failed,
        reason,
        retryable,
    } = failed;
    let reached = tracker.clone();
    for request in undo.iter().rev().flatten() {
        let Err(error) = sender.send(&request.request) else {
            tracker.record(&request.request);
            continue;
        };
        let mut rollback_reason = undo_failure(request, &error);
        if let SendError::Refused(why) = &error {
            tell(&tracker.refusal(sender, request, why, true));
            if request.step == ApplyStep::ScreenSize {
                match restore_dark(sender, &mut tracker, &reached, screen, &mut tell) {
                    Ok(()) => break,
                    Err(then) => {
                        rollback_reason =
                            format!("{rollback_reason}; with every output off first: {then}");
                    }
                }
            }
        }
        return ApplyError::RollbackFailed {
            output: failed.output.clone(),
            step: failed.step,
            reason,
            rollback_reason,
        };
    }
    ApplyError::StepFailed {
        output: failed.output.clone(),
        step: failed.step,
        reason,
        retryable,
    }
}

/// "undoing step 'configure' on DP-1: the server answered FAILED".
fn undo_failure(request: &PlannedRequest, error: &SendError) -> String {
    let on = request
        .output
        .as_ref()
        .map(|output| format!(" on {output}"))
        .unwrap_or_default();
    let why = match error {
        SendError::Refused(why) => why.clone(),
        SendError::Failed => FAILED.into(),
        SendError::ConnectionLost(lost) => format!("connection lost: {lost}"),
    };
    format!("undoing step '{}'{on}: {why}", request.step)
}

/// Puts everything back as it was before the apply, on a screen of `screen`, whatever the
/// server has now: every CRTC off, the size, then the CRTCs one by one and the primary output.
/// `reached` is what the server had when the apply failed; see the module docs for what is lit
/// when the size is refused again. The error is the first failure; what comes after it is still
/// sent, unless the connection is lost, so that outputs are lit.
fn restore_dark<S: Sender + ?Sized>(
    sender: &mut S,
    tracker: &mut Tracker<'_>,
    reached: &Tracker<'_>,
    screen: &ScreenInfo,
    tell: &mut impl FnMut(&Refusal<'_>),
) -> Result<(), String> {
    let before = Tracker::new(tracker.state, screen);
    let mut first = None;
    // `Err` when the connection is lost; `Ok(false)` when the request was refused.
    let mut send =
        |tracker: &mut Tracker<'_>, request: &PlannedRequest| match sender.send(&request.request) {
            Ok(()) => {
                tracker.record(&request.request);
                Ok(true)
            }
            Err(error) => {
                let why = undo_failure(request, &error);
                match &error {
                    SendError::ConnectionLost(_) => {
                        return Err(match first.take() {
                            Some(first) => format!("{first}; {why}"),
                            None => why,
                        });
                    }
                    SendError::Refused(reason) => {
                        tell(&tracker.refusal(sender, request, reason, true));
                    }
                    SendError::Failed => tell(&tracker.refusal(sender, request, FAILED, true)),
                }
                first.get_or_insert(why);
                Ok(false)
            }
        };

    for shown in tracker.lit() {
        let request = PlannedRequest {
            step: ApplyStep::Disable,
            output: tracker.first_name(&shown.config),
            request: Request::SetCrtcConfig(off(shown.config.crtc)),
        };
        send(tracker, &request)?;
    }
    let resized = send(tracker, &before.set_size())?;
    let (width, height, ..) = tracker.screen;
    let target = if resized || before.fits(width, height) {
        &before
    } else if !reached.lit().is_empty() {
        reached
    } else {
        &before.at_origin(width, height)
    };
    for crtc in &target.crtcs {
        let id = crtc.config.crtc;
        let output = tracker.first_name(&crtc.config);
        // Without a configure to put it in effect, a transform would stay pending.
        let now = tracker.crtc(id);
        let differs = now.is_some_and(|now| {
            now.config != crtc.config
                || now.transform != crtc.transform
                || now.filter != crtc.filter
        });
        if !differs && now.is_none_or(|now| now.pending.is_none()) {
            continue;
        }
        if crtc.transforms {
            let request = PlannedRequest {
                step: ApplyStep::Scale,
                output: output.clone(),
                request: Request::SetCrtcTransform {
                    crtc: id,
                    transform: crtc.transform,
                    filter: crtc.filter.clone(),
                },
            };
            send(tracker, &request)?;
        }
        let request = PlannedRequest {
            step: if crtc.config.mode == 0 {
                ApplyStep::Disable
            } else {
                ApplyStep::Configure
            },
            output,
            request: Request::SetCrtcConfig(crtc.config.clone()),
        };
        send(tracker, &request)?;
    }
    if tracker.primary != target.primary {
        send(tracker, &target.set_primary())?;
    }
    first.map_or(Ok(()), Err)
}

fn crtc_of(request: &Request) -> Option<u32> {
    match request {
        Request::SetCrtcConfig(config) => Some(config.crtc),
        Request::SetCrtcTransform { crtc, .. } => Some(*crtc),
        Request::SetScreenSize { .. } | Request::SetOutputPrimary { .. } => None,
    }
}

/// What the server holds as the requests go out, as far as they change it.
#[derive(Clone)]
struct Tracker<'a> {
    state: &'a RandrState,
    crtcs: Vec<TrackedCrtc>,
    screen: (u16, u16, u32, u32),
    primary: u32,
}

#[derive(Clone)]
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

    /// The name of the first output of `config`.
    fn first_name(&self, config: &CrtcConfig) -> Option<ConnectorName> {
        config.outputs.first().and_then(|&id| self.name(id))
    }

    /// The CRTCs that are lit.
    fn lit(&self) -> Vec<Expected> {
        self.crtcs
            .iter()
            .filter(|crtc| crtc.config.mode != 0)
            .map(|crtc| Expected {
                config: crtc.config.clone(),
                transform: crtc.transform,
            })
            .collect()
    }

    /// Whether every CRTC lit in the state of the plan fits a screen of this size.
    fn fits(&self, width: u16, height: u16) -> bool {
        self.state.crtcs.iter().all(|crtc| {
            let reach = |start: i16, extent: u16| i32::from(start) + i32::from(extent);
            let shown = (reach(crtc.x, crtc.width), reach(crtc.y, crtc.height));
            let bare = bare_reach(self.state, crtc);
            crtc.mode == 0
                || (shown.0.max(bare.0) <= i32::from(width)
                    && shown.1.max(bare.1) <= i32::from(height))
        })
    }

    /// This with every CRTC that is lit in the state of the plan at 0,0, or off where it does
    /// not fit a screen of this size even there.
    fn at_origin(&self, width: u16, height: u16) -> Self {
        let mut moved = self.clone();
        for crtc in &mut moved.crtcs {
            let id = crtc.config.crtc;
            let fits = self.state.crtcs.iter().any(|info| {
                let info = CrtcInfo {
                    x: 0,
                    y: 0,
                    ..info.clone()
                };
                let bare = bare_reach(self.state, &info);
                info.id == id
                    && bare.0.max(info.width.into()) <= i32::from(width)
                    && bare.1.max(info.height.into()) <= i32::from(height)
            });
            if crtc.config.mode != 0 {
                crtc.config = match fits {
                    true => CrtcConfig {
                        x: 0,
                        y: 0,
                        ..crtc.config.clone()
                    },
                    false => off(id),
                };
            }
        }
        moved
    }

    /// What to tell of `request`, refused for `reason`.
    fn refusal<'b, S: Sender + ?Sized>(
        &self,
        sender: &mut S,
        request: &'b PlannedRequest,
        reason: &'b str,
        undoing: bool,
    ) -> Refusal<'b> {
        Refusal {
            request,
            reason,
            undoing,
            crtcs: (request.step == ApplyStep::ScreenSize)
                .then(|| (sender.read_back(), self.lit())),
        }
    }

    /// The request that gives the screen the size it has here.
    fn set_size(&self) -> PlannedRequest {
        let (width, height, width_mm, height_mm) = self.screen;
        PlannedRequest {
            step: ApplyStep::ScreenSize,
            output: None,
            request: Request::SetScreenSize {
                width,
                height,
                width_mm,
                height_mm,
            },
        }
    }

    /// The request that makes the output primary that is so here.
    fn set_primary(&self) -> PlannedRequest {
        PlannedRequest {
            step: ApplyStep::Primary,
            output: self.name(self.primary),
            request: Request::SetOutputPrimary {
                output: self.primary,
            },
        }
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
            Request::SetScreenSize { .. } => vec![self.set_size()],
            Request::SetOutputPrimary { .. } => vec![self.set_primary()],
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
