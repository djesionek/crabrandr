//! When the loop opens the chooser (`on_unknown_setup = "chooser"`, R-DMN-2): for a setup no
//! profile matches, and after the setup's profile failed to apply (SPEC §7 case 5).
//!
//! Once for each setup while the daemon runs, however often it looks; again only after that
//! setup got a layout in between. Never while paused or during a trial: a trial postpones the
//! look, and a chooser a pause holds back opens at `resume` for the setup then on screen, if
//! that has no profile. Opening it applies nothing.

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

impl MatchLoop {
    /// Opens the chooser a pause held back, unless it is no longer wanted.
    pub(super) async fn offer_held(&mut self) {
        if self.applies.trial_running() {
            return;
        }
        self.held = false;
        if self.applies.active_profile().await.is_none() {
            self.offer_chooser();
        }
    }

    /// Opens the chooser for the setup last looked at, if it is due one.
    pub(super) fn offer_chooser(&mut self) -> Offer {
        let (Some(chooser), Some(setup)) = (&self.config.chooser, &self.last) else {
            return Offer::None;
        };
        if !self.applies.chooser_wanted() {
            return Offer::None;
        }
        if self.offered.contains(setup) {
            return Offer::Had;
        }
        if self.applies.paused() {
            self.held = true;
            return Offer::Held;
        }
        if self.applies.trial_running() {
            return Offer::Trial;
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
