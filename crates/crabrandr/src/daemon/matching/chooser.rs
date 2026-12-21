//! When the loop opens the chooser (`on_unknown_setup = "chooser"`, R-DMN-2): for a setup no
//! profile matches, and after the setup's profile failed to apply (SPEC §7 case 5).
//!
//! Once for each setup while the daemon runs, however often it looks; again only after that
//! setup got a layout in between, from a look or from the user. Never while paused or during a
//! trial: a chooser either holds back opens once both are over, for the setup then on screen,
//! if that has no profile or is the one whose profile failed. A layout the user gave that
//! setup meanwhile cancels it. Opening it applies nothing.

use crabrandr_core::model::Fingerprint;

use super::MatchLoop;

/// What became of the wish to open the chooser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Offer {
    Opened,
    /// The daemon is paused.
    Held,
    /// None is wanted or none can be opened: `chooser` behaves like `nothing`.
    None,
    /// This setup had its chooser.
    Had,
    /// A trial started since the look.
    Trial,
}

/// A chooser that waits for a pause or a trial to end.
#[derive(Debug)]
pub(super) struct Held {
    pub(super) setup: Fingerprint,
    /// Its profile failed to apply, so having one is no reason not to open.
    failed: bool,
}

impl MatchLoop {
    /// Opens the chooser a pause or a trial held back, unless it is no longer wanted.
    pub(super) async fn offer_held(&mut self) {
        if self.applies.trial_running() {
            return;
        }
        let Some(held) = self.held.take() else {
            return;
        };
        let failed = held.failed && self.last.as_ref() == Some(&held.setup);
        if failed || self.applies.active_profile().await.is_none() {
            self.offer_chooser(failed);
        }
    }

    /// Opens the chooser for the setup last looked at, if it is due one. `failed`: its
    /// profile failed to apply.
    pub(super) fn offer_chooser(&mut self, failed: bool) -> Offer {
        let (Some(chooser), Some(setup)) = (&self.config.chooser, &self.last) else {
            return Offer::None;
        };
        if !self.applies.chooser_wanted() {
            return Offer::None;
        }
        if self.offered.contains(setup) {
            return Offer::Had;
        }
        let (paused, trial) = (self.applies.paused(), self.applies.trial_running());
        if paused || trial {
            self.held = Some(Held {
                setup: setup.clone(),
                failed,
            });
            return if paused { Offer::Held } else { Offer::Trial };
        }
        // Marked even when it fails: the same failure is not said at every look.
        self.offered.insert(setup.clone());
        match chooser.open() {
            Ok(()) => {
                tracing::info!("opened the chooser");
                Offer::Opened
            }
            Err(why) => {
                tracing::warn!(%why, "cannot open the chooser");
                Offer::None
            }
        }
    }
}
