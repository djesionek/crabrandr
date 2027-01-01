//! The routes to a layout (R-X11-3). An apply first takes the direct one, the plan that
//! changes the least ([`plan`](crate::plan::plan)). A driver can refuse that way though it can
//! show the layout: an old mode on one output still holds bandwidth of a dock's link, or a
//! display pipe, that the output being configured needs. So when the server answers `FAILED`
//! to a configure and the layout before is back, the apply takes the gentle route
//! ([`plan_gently`]), which turns off what changes first. It does so even where both routes
//! are the same requests (nothing old is in the way): a dock that was not ready may be now.
//!
//! The server can also refuse the screen size though every lit output fits. xorg-server 26.1
//! does where it counts the position of an output twice. On a server known to do so, the direct
//! and the gentle route turn such outputs off before the resize, so nothing is refused; on one
//! that may do so, a refusal tells ([`size_check`](crate::size_check)). A driver may refuse a
//! size for reasons of its own. Then, on either route and once the layout before is back, the
//! apply takes the dark route ([`plan_dark`]), the order of `xrandr`: every CRTC off, the
//! resize, then one output at a time.
//!
//! The dark route is not taken at once where moved outputs are to be lit during a resize to a
//! smaller screen. That would spare the outputs that are refused a change there and back, but
//! would turn every screen dark for a moment on each such apply (closing the lid of a docked
//! laptop is one), also where the server accepts the resize. What makes a driver refuse one is
//! not known, so it cannot be told beforehand.
//!
//! Each route is all or nothing by itself ([`exec`](crate::exec)), is planned from the state
//! read right before it, and runs under a server grab of its own, so other clients are served
//! in between. Nothing here waits. Trying again after a while is the daemon's job (R-DMN-1).

use std::fmt;

use crabrandr_core::backend::{ApplyError, ApplyStep, BackendError};
use crabrandr_core::model::ResolvedLayout;

use crate::exec::{Refusal, Sender, execute_telling};
use crate::plan::{CrtcConfig, PlanError, PlannedRequest, Request, plan, plan_dark, plan_gently};
use crate::shown::{explain, mode};
use crate::size_check::SizeCheck;
use crate::state::{RandrState, ScreenInfo};

#[cfg(test)]
mod tests;

/// A way to a layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// [`plan`]
    Direct,
    /// [`plan_gently`]
    Gentle,
    /// [`plan_dark`]
    Dark,
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Direct => "direct",
            Self::Gentle => "gentle",
            Self::Dark => "dark",
        })
    }
}

impl Route {
    /// The requests of this route from `state` on a screen of `screen` to `layout`, for a
    /// server that checks a screen size by `check`.
    pub fn plan(
        self,
        state: &RandrState,
        screen: &ScreenInfo,
        layout: &ResolvedLayout,
        check: SizeCheck,
    ) -> Result<Vec<PlannedRequest>, PlanError> {
        match self {
            Self::Direct => plan(state, screen, layout, check),
            Self::Gentle => plan_gently(state, screen, layout, check),
            Self::Dark => plan_dark(state, screen, layout),
        }
    }

    /// The route to take after this one ended with `error`, if another may work: only when
    /// the layout before is back.
    fn after(self, error: &ApplyError) -> Option<Self> {
        match error {
            ApplyError::StepFailed {
                step: ApplyStep::ScreenSize,
                ..
            } if self != Self::Dark => Some(Self::Dark),
            error if self == Self::Direct && error.is_retryable() => Some(Self::Gentle),
            _ => None,
        }
    }

    /// [Executes](crate::exec::execute) `requests`, the plan of this route, and logs every
    /// request that was refused.
    pub fn execute<S: Sender + ?Sized>(
        self,
        sender: &mut S,
        state: &RandrState,
        screen: &ScreenInfo,
        requests: &[PlannedRequest],
    ) -> Result<(), ApplyError> {
        execute_telling(sender, state, screen, requests, |refused| {
            tracing::warn!("{}", told(self, state, refused));
        })
    }
}

/// Applies a layout by `attempt`, which takes the route it is given: the direct one, then the
/// one that suits why the last was refused ([`Route::after`]), each at most once.
///
/// When a route could not even start (the state could not be read, or the layout does not fit
/// it any more), the result is still that of the one before: its rollback is the last thing
/// that happened to the screen.
pub fn by_routes(
    mut attempt: impl FnMut(Route) -> Result<(), ApplyError>,
) -> Result<(), ApplyError> {
    let mut route = Route::Direct;
    let mut result = attempt(route);
    while let Err(refused) = &result
        && let Some(next) = route.after(refused)
    {
        match attempt(next) {
            Ok(()) => {
                tracing::info!("the {next} route worked; the layout is applied");
                return Ok(());
            }
            Err(
                error @ (ApplyError::Rejected { .. }
                | ApplyError::NoEnabledOutput
                | ApplyError::Backend(BackendError::Request(_))),
            ) => {
                tracing::warn!(%error, "the {next} route could not be taken");
                return result;
            }
            Err(error) => result = Err(error),
        }
        route = next;
    }
    result
}

/// The log line for `refused`, sent on `route` planned for `state`.
fn told(route: Route, state: &RandrState, refused: &Refusal<'_>) -> String {
    let mut line = refusal(route, state, refused.request, refused.reason);
    if refused.undoing {
        line = format!("restoring the layout before: {line}");
    }
    if let (Some((shown, expected)), &Request::SetScreenSize { width, height, .. }) =
        (&refused.crtcs, &refused.request.request)
    {
        line = format!(
            "{line}; {}",
            explain(shown.as_ref(), expected, width, height, refused.check)
        );
    }
    line
}

/// The log line for `refused`, a request of `route` planned for `state`: the output, mode,
/// rate, position and CRTC asked for.
fn refusal(route: Route, state: &RandrState, refused: &PlannedRequest, reason: &str) -> String {
    let what = match &refused.request {
        Request::SetCrtcConfig(config) if config.mode != 0 => lit(state, config),
        Request::SetCrtcConfig(CrtcConfig { crtc, .. })
        | Request::SetCrtcTransform { crtc, .. } => match &refused.output {
            Some(output) => format!("{output}, CRTC {crtc}"),
            None => format!("CRTC {crtc}"),
        },
        Request::SetScreenSize { width, height, .. } => format!("{width}x{height}"),
        Request::SetOutputPrimary { .. } => match &refused.output {
            Some(output) => output.to_string(),
            None => "none".to_owned(),
        },
    };
    format!(
        "{route} route: step '{}' refused for {what}: {reason}",
        refused.step
    )
}

/// "DP-2 at 2560x1440 59.951 Hz, position 1920,0, CRTC 49".
fn lit(state: &RandrState, config: &CrtcConfig) -> String {
    let names: Vec<_> = state
        .outputs
        .iter()
        .filter(|output| config.outputs.contains(&output.id))
        .map(|output| String::from_utf8_lossy(&output.name))
        .collect();
    let mode = mode(state, config.mode);
    format!(
        "{} at {mode}, position {},{}, CRTC {}",
        names.join("+"),
        config.x,
        config.y,
        config.crtc
    )
}
