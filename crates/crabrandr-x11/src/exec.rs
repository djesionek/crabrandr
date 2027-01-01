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
//!   see below), or the connection went away while undoing; the reason for that, the first if
//!   there are several, comes after the refused step's. The layout is partly applied. After a
//!   refusal the rest is still undone, so that no output stays dark because of another one;
//!   a lost connection ends it. A [`Sender`] that lost its connection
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
//! its size from before, and every CRTC that was on is set as it was. (The primary output is
//! the last request of every plan, so it has not changed when something is undone.) If the
//! server refuses the size even then, outputs are lit again all the same: as before the apply
//! if that fits the size the screen has, else as they were when the apply failed. That is still
//! a [`ApplyError::RollbackFailed`]. When an undo before the size was refused already, the
//! layout before cannot be had, and what is lit is not turned off for it.
//!
//! When undoing failed and no connected output is lit after it, the screen must not stay dark
//! if any output can be lit (R-X11-5). Until one is, these are tried at the size the screen has:
//! the layout before, if it fits; every output of the layout before at 0,0, then where it was, if it fits there; the layout that was asked for; every
//! output of that at 0,0. Nothing else is made up here: an output or a mode of neither layout is for the apply engine to choose (see
//! below). So the screen stays dark only when the driver refuses every one of them.
//!
//! A server that counts positions twice ([`SizeCheck::CountsTwice`]) can refuse the size from
//! before with a CRTC lit that it took the new size with. Where undoing in reverse would meet
//! that, everything goes back in another order, so that the size is not refused. A CRTC that the
//! server would count past the old size is set as it was at once, if it is within the old size
//! then, and else turned off; so is one that holds an output another one had. Then the size is
//! set, and then every CRTC as it was that is not so yet. Each is configured once at most, and
//! those not in the way stay lit.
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
use crate::shown::{Shown, bare_reach, past_only_as_counted};
use crate::size_check::{SizeCheck, counted_reach};
use crate::state::{RandrState, ScreenInfo};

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

    /// How the server checks a new screen size, as far as it is known.
    fn size_check(&self) -> SizeCheck {
        SizeCheck::Sound
    }

    /// Told when a refusal showed that the server counts positions twice, which was
    /// [`SizeCheck::Unknown`] until then.
    fn counts_twice(&mut self) {}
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
    /// How the server checks a screen size, after what this refusal told.
    pub(crate) check: SizeCheck,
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
                return Err(roll_back(
                    sender, failed, &undo, tracker, screen, plan, tell,
                ));
            }
            Err(SendError::Failed) => {
                tell(&tracker.refusal(sender, planned, FAILED, false));
                // Only to turn something on: that may go another way, or a little later.
                let failed = Failed {
                    planned,
                    reason: FAILED.into(),
                    retryable: planned.step == ApplyStep::Configure,
                };
                return Err(roll_back(
                    sender, failed, &undo, tracker, screen, plan, tell,
                ));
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
/// now, `screen` the screen before the apply, `plan` all requests of the apply.
fn roll_back<S: Sender + ?Sized>(
    sender: &mut S,
    failed: Failed<'_>,
    undo: &[Vec<PlannedRequest>],
    tracker: Tracker<'_>,
    screen: &ScreenInfo,
    plan: &[PlannedRequest],
    tell: impl FnMut(&Refusal<'_>),
) -> ApplyError {
    let before = Tracker::new(tracker.state, screen);
    let reached = tracker.clone();
    let mut undoing = Undoing {
        sender,
        tracker,
        tell,
        failure: None,
    };
    // A lost connection is in `failure` and nothing more can be sent.
    let _: Result<(), Lost> = undoing.undo(undo, &before, &reached).and_then(|()| {
        if undoing.failure.is_some() && !undoing.tracker.shows_something() {
            undoing.light_something(&before, plan)
        } else {
            Ok(())
        }
    });
    let Failed {
        planned: failed,
        reason,
        retryable,
    } = failed;
    match undoing.failure {
        None => ApplyError::StepFailed {
            output: failed.output.clone(),
            step: failed.step,
            reason,
            retryable,
        },
        Some(rollback_reason) => ApplyError::RollbackFailed {
            output: failed.output.clone(),
            step: failed.step,
            reason,
            rollback_reason,
        },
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

/// The connection was lost while undoing.
struct Lost;

/// A rollback under way.
struct Undoing<'s, 'a, S: ?Sized, T> {
    sender: &'s mut S,
    /// What the server has now.
    tracker: Tracker<'a>,
    tell: T,
    /// Why the layout before is not back: the first refusal, and a lost connection.
    failure: Option<String>,
}

impl<S: Sender + ?Sized, T: FnMut(&Refusal<'_>)> Undoing<'_, '_, S, T> {
    /// Sends `request` and says whether the server carried it out; notes and tells a refusal.
    fn send(&mut self, request: &PlannedRequest) -> Result<bool, Lost> {
        let Err(error) = self.sender.send(&request.request) else {
            self.tracker.record(&request.request);
            return Ok(true);
        };
        let why = undo_failure(request, &error);
        let reason = match &error {
            SendError::ConnectionLost(_) => {
                self.failure = Some(match self.failure.take() {
                    Some(first) => format!("{first}; {why}"),
                    None => why,
                });
                return Err(Lost);
            }
            SendError::Refused(reason) => reason,
            SendError::Failed => FAILED,
        };
        (self.tell)(&self.tracker.refusal(self.sender, request, reason, true));
        self.failure.get_or_insert(why);
        Ok(false)
    }

    /// Sends `undo`, last first. A refused one does not keep the others from being sent; for
    /// a refused screen size see the module docs.
    fn undo(
        &mut self,
        undo: &[Vec<PlannedRequest>],
        before: &Tracker<'_>,
        reached: &Tracker<'_>,
    ) -> Result<(), Lost> {
        if self.sender.size_check() == SizeCheck::CountsTwice
            && self.tracker.meets_a_size_counted_past(undo)
        {
            return self.restore_counted(before, reached);
        }
        for request in undo.iter().rev().flatten() {
            let whole = self.failure.is_none();
            if self.send(request)? || request.step != ApplyStep::ScreenSize || !whole {
                continue;
            }
            return self.size_refused(before, reached);
        }
        Ok(())
    }

    /// Goes on by [`restore_dark`](Self::restore_dark) after the server refused the size from
    /// `before`, the first thing it refused.
    fn size_refused(&mut self, before: &Tracker<'_>, reached: &Tracker<'_>) -> Result<(), Lost> {
        let size = self.failure.take().unwrap_or_default();
        let restored = self.restore_dark(before, reached);
        self.failure = self
            .failure
            .take()
            .map(|then| format!("{size}; with every output off first: {then}"));
        restored
    }

    /// Puts everything back as it was `before` the apply on a server that counts positions
    /// twice, with only those CRTCs off during the resize that would be in its way; see the
    /// module docs. `reached` as in [`restore_dark`](Self::restore_dark).
    fn restore_counted(&mut self, before: &Tracker<'_>, reached: &Tracker<'_>) -> Result<(), Lost> {
        let (width, height, ..) = before.screen;
        let old = (width, height);
        let (width, height, ..) = reached.screen;
        let mut first = Vec::new();
        for (now, then) in reached.crtcs.iter().zip(&before.crtcs) {
            if now.config.mode == 0 {
                continue;
            }
            let free = !before.needs_outputs_of(now);
            if then.config.mode == 0 {
                self.set(then)?;
            } else if free && reached.passes(now, old) {
                // Stays as it is for now.
            } else if free && before.passes(then, old) && before.shows_within(then, (width, height))
            {
                first.push(then);
            } else {
                self.send(&PlannedRequest {
                    step: ApplyStep::Disable,
                    output: self.tracker.first_name(&now.config),
                    request: Request::SetCrtcConfig(off(now.config.crtc)),
                })?;
            }
        }
        for then in first {
            self.set(then)?;
        }
        let whole = self.failure.is_none();
        let resized = self.send(&before.set_size())?;
        if !resized && whole {
            return self.size_refused(before, reached);
        }
        let target = if resized || before.fits(self.tracker.screen) {
            before
        } else {
            reached
        };
        for crtc in &target.crtcs {
            self.set(crtc)?;
        }
        Ok(())
    }

    /// Puts everything back as it was `before` the apply, whatever the server has now: every
    /// CRTC off, the size, then the CRTCs one by one. `reached` is what the server had when the
    /// apply failed, lit instead when the size is refused again and `before` does not fit.
    fn restore_dark(&mut self, before: &Tracker<'_>, reached: &Tracker<'_>) -> Result<(), Lost> {
        for shown in self.tracker.lit() {
            let request = PlannedRequest {
                step: ApplyStep::Disable,
                output: self.tracker.first_name(&shown.config),
                request: Request::SetCrtcConfig(off(shown.config.crtc)),
            };
            self.send(&request)?;
        }
        let resized = self.send(&before.set_size())?;
        let target = if resized || before.fits(self.tracker.screen) {
            before
        } else {
            reached
        };
        for crtc in &target.crtcs {
            self.set(crtc)?;
        }
        Ok(())
    }

    /// Lights outputs, now that no connected one is lit: tries the layouts the module docs
    /// list, until one of them shows something.
    fn light_something(
        &mut self,
        before: &Tracker<'_>,
        plan: &[PlannedRequest],
    ) -> Result<(), Lost> {
        let mut wanted = before.clone();
        for planned in plan {
            wanted.record(&planned.request);
        }
        let fitting = before.fits(self.tracker.screen).then(|| before.clone());
        let layouts = fitting.into_iter().chain([
            before.at_origin(),
            before.clone(),
            wanted.clone(),
            wanted.at_origin(),
        ]);
        for layout in layouts {
            for crtc in layout.crtcs.iter().filter(|crtc| crtc.config.mode != 0) {
                self.set(crtc)?;
            }
            if self.tracker.shows_something() {
                break;
            }
        }
        Ok(())
    }

    /// Makes a CRTC show what `crtc` says, if it does not.
    fn set(&mut self, crtc: &TrackedCrtc) -> Result<(), Lost> {
        let id = crtc.config.crtc;
        let output = self.tracker.first_name(&crtc.config);
        // Without a configure to put it in effect, a transform would stay pending.
        let now = self.tracker.crtc(id);
        let differs = now.is_some_and(|now| {
            now.config != crtc.config
                || now.transform != crtc.transform
                || now.filter != crtc.filter
        });
        if !differs && now.is_none_or(|now| now.pending.is_none()) {
            return Ok(());
        }
        if crtc.transforms {
            self.send(&PlannedRequest {
                step: ApplyStep::Scale,
                output: output.clone(),
                request: Request::SetCrtcTransform {
                    crtc: id,
                    transform: crtc.transform,
                    filter: crtc.filter.clone(),
                },
            })?;
        }
        self.send(&PlannedRequest {
            step: if crtc.config.mode == 0 {
                ApplyStep::Disable
            } else {
                ApplyStep::Configure
            },
            output,
            request: Request::SetCrtcConfig(crtc.config.clone()),
        })?;
        Ok(())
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

    /// Whether a connected output is lit. A monitor that was unplugged may still be on its
    /// CRTC: nobody sees it.
    fn shows_something(&self) -> bool {
        self.state.outputs.iter().any(|output| {
            output.connection != u8::from(randr::Connection::DISCONNECTED)
                && self
                    .crtcs
                    .iter()
                    .any(|crtc| crtc.config.mode != 0 && crtc.config.outputs.contains(&output.id))
        })
    }

    /// Whether every CRTC lit in the state of the plan fits a screen of the size `screen`.
    fn fits(&self, (width, height, ..): (u16, u16, u32, u32)) -> bool {
        self.state.crtcs.iter().all(|crtc| {
            let reach = |start: i16, extent: u16| i32::from(start) + i32::from(extent);
            let shown = (reach(crtc.x, crtc.width), reach(crtc.y, crtc.height));
            let bare = bare_reach(self.state, crtc);
            crtc.mode == 0
                || (shown.0.max(bare.0) <= i32::from(width)
                    && shown.1.max(bare.1) <= i32::from(height))
        })
    }

    /// How far `crtc` reaches at `position`, as a server that counts positions twice counts it;
    /// at 0,0 the count is right.
    fn counted(&self, crtc: &TrackedCrtc, position: (i16, i16)) -> (i32, i32) {
        let mode = self.state.mode_size(crtc.config.mode).unwrap_or_default();
        let (right, bottom) = counted_reach(mode, position, crtc.config.rotation, &crtc.transform);
        (right.into(), bottom.into())
    }

    /// Whether what `crtc` shows, if it is lit, is within a screen of that size.
    fn shows_within(&self, crtc: &TrackedCrtc, (width, height): (u16, u16)) -> bool {
        let extent = self.counted(crtc, (0, 0));
        crtc.config.mode == 0
            || (i32::from(crtc.config.x) + extent.0 <= i32::from(width)
                && i32::from(crtc.config.y) + extent.1 <= i32::from(height))
    }

    /// Whether a server that counts positions twice sets a screen of that size with `crtc` as
    /// it is.
    fn passes(&self, crtc: &TrackedCrtc, (width, height): (u16, u16)) -> bool {
        let (right, bottom) = self.counted(crtc, (crtc.config.x, crtc.config.y));
        crtc.config.mode == 0
            || (right <= i32::from(width)
                && bottom <= i32::from(height)
                && self.shows_within(crtc, (width, height)))
    }

    /// Whether the server, if it counts positions twice, would refuse a screen size of `undo`,
    /// sent last first from here on.
    fn meets_a_size_counted_past(&self, undo: &[Vec<PlannedRequest>]) -> bool {
        let mut server = self.clone();
        undo.iter().rev().flatten().any(|planned| {
            let refused = match planned.request {
                Request::SetScreenSize { width, height, .. } => server
                    .crtcs
                    .iter()
                    .any(|crtc| !server.passes(crtc, (width, height))),
                _ => false,
            };
            server.record(&planned.request);
            refused
        })
    }

    /// Whether a CRTC other than `crtc` has one of its outputs here.
    fn needs_outputs_of(&self, crtc: &TrackedCrtc) -> bool {
        self.crtcs
            .iter()
            .filter(|other| other.config.crtc != crtc.config.crtc)
            .flat_map(|other| &other.config.outputs)
            .any(|output| crtc.config.outputs.contains(output))
    }

    /// This with every CRTC that is lit at 0,0.
    fn at_origin(&self) -> Self {
        let mut moved = self.clone();
        for crtc in &mut moved.crtcs {
            (crtc.config.x, crtc.config.y) = (0, 0);
        }
        moved
    }

    /// What to tell of `request`, refused for `reason`. A refused screen size that only a
    /// server counting positions twice would refuse tells that this one does.
    fn refusal<'b, S: Sender + ?Sized>(
        &self,
        sender: &mut S,
        request: &'b PlannedRequest,
        reason: &'b str,
        undoing: bool,
    ) -> Refusal<'b> {
        let crtcs = match request.request {
            Request::SetScreenSize { width, height, .. } => {
                let shown = sender.read_back();
                if sender.size_check() == SizeCheck::Unknown
                    && shown
                        .as_ref()
                        .is_some_and(|shown| past_only_as_counted(&shown.state, width, height))
                {
                    sender.counts_twice();
                }
                Some((shown, self.lit()))
            }
            _ => None,
        };
        Refusal {
            request,
            reason,
            undoing,
            crtcs,
            check: sender.size_check(),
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
