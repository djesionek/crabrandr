//! The two routes to a layout (R-X11-3). An apply first takes the direct one, the plan that
//! changes the least ([`plan`](crate::plan::plan)). A driver can refuse that way though it can
//! show the layout: an old mode on one output still holds bandwidth of a dock's link, or a
//! display pipe, that the output being configured needs. So when the server answers `FAILED`
//! to a configure and the layout before is back, the apply takes the gentle route
//! ([`plan_gently`]), which turns off what changes first. It does so even where both routes
//! are the same requests (nothing old is in the way): a dock that was not ready may be now.
//!
//! Each route is all or nothing by itself ([`exec`](crate::exec)), is planned from the state
//! read right before it, and runs under a server grab of its own, so other clients are served
//! in between. Nothing here waits. Trying again after a while is the daemon's job (R-DMN-1).

use std::fmt;

use crabrandr_core::backend::{ApplyError, BackendError};
use crabrandr_core::model::ResolvedLayout;

use crate::exec::{Sender, execute_telling};
use crate::plan::{CrtcConfig, PlanError, PlannedRequest, Request, plan, plan_gently};
use crate::state::{RandrState, ScreenInfo};
use crate::translate::core_mode;

#[cfg(test)]
mod tests;

/// A way to a layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// [`plan`]
    Direct,
    /// [`plan_gently`]
    Gentle,
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Direct => "direct",
            Self::Gentle => "gentle",
        })
    }
}

impl Route {
    /// The requests of this route from `state` on a screen of `screen` to `layout`.
    pub fn plan(
        self,
        state: &RandrState,
        screen: &ScreenInfo,
        layout: &ResolvedLayout,
    ) -> Result<Vec<PlannedRequest>, PlanError> {
        match self {
            Self::Direct => plan(state, screen, layout),
            Self::Gentle => plan_gently(state, screen, layout),
        }
    }

    /// [Executes](crate::exec::execute) `requests`, the plan of this route, and logs the
    /// request that was refused.
    pub fn execute<S: Sender + ?Sized>(
        self,
        sender: &mut S,
        state: &RandrState,
        screen: &ScreenInfo,
        requests: &[PlannedRequest],
    ) -> Result<(), ApplyError> {
        execute_telling(sender, state, screen, requests, |refused, reason| {
            tracing::warn!("{}", refusal(self, state, refused, reason));
        })
    }
}

/// Applies a layout by `attempt`, which takes the route it is given: the direct one, and the
/// gentle one when the driver could not carry the direct one out.
///
/// When the gentle route could not even start (the state could not be read, or the layout does
/// not fit it any more), the result is still that of the direct one: its rollback is the last
/// thing that happened to the screen.
pub fn by_routes(
    mut attempt: impl FnMut(Route) -> Result<(), ApplyError>,
) -> Result<(), ApplyError> {
    let refused = match attempt(Route::Direct) {
        Err(error) if error.is_retryable() => error,
        result => return result,
    };
    match attempt(Route::Gentle) {
        Ok(()) => {
            tracing::info!("the gentle route worked; the layout is applied");
            Ok(())
        }
        Err(
            error @ (ApplyError::Rejected { .. }
            | ApplyError::NoEnabledOutput
            | ApplyError::Backend(BackendError::Request(_))),
        ) => {
            tracing::warn!(%error, "the gentle route could not be taken");
            Err(refused)
        }
        Err(error) => Err(error),
    }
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
    let mode = match state.modes.iter().find(|mode| mode.id == config.mode) {
        Some(info) => {
            let mode = core_mode(info);
            let scan = if mode.interlaced { "i" } else { "" };
            let rate = match mode.refresh {
                Some(rate) => format!("{} Hz", rate.hz()),
                None => "unknown rate".to_owned(),
            };
            format!("{}x{}{scan} {rate}", mode.width, mode.height)
        }
        None => format!("mode {}", config.mode),
    };
    format!(
        "{} at {mode}, position {},{}, CRTC {}",
        names.join("+"),
        config.x,
        config.y,
        config.crtc
    )
}
