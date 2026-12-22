//! When the loop opens the chooser (`on_unknown_setup = "chooser"`, R-DMN-2): for a setup no
//! profile matches, and after the setup's profile failed to apply (SPEC §7 case 5).
//!
//! At most once from when a setup appears until another one is on screen, however often the
//! loop looks. When the setup appears again it gets another, unless the user *dismissed* the
//! earlier one: closed it, or chose in it, while its setup was still on screen. One that was
//! still open when the setup changed, that was closed only later, that crashed or that could
//! not be started was never answered. A dismissed setup gets a chooser again only after it
//! got a layout in between, from a look or from the user.
//!
//! A chooser that ends while a change has not settled is decided by the next look: if that
//! finds the same setup, it was dismissed. During a trial no look is made: the setup is only
//! read once a change settled, so that one left and found again in between is noticed. When it
//! cannot be read, the end of that chooser is no answer.
//!
//! Never while paused or during a trial: a chooser either holds back opens once both are
//! over, for the setup then on screen, if that has no profile or is the one whose profile
//! failed. A layout the user gave that setup meanwhile cancels it. Opening it applies
//! nothing.

use crabrandr_core::model::Fingerprint;

use super::MatchLoop;
use crate::chooser::Opened;

/// What became of the wish to open the chooser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Offer {
    Opened,
    /// The daemon is paused.
    Held,
    /// None is wanted or none can be opened: `chooser` behaves like `nothing`.
    None,
    /// The setup had its chooser, or was said to get none, since it appeared.
    Had,
    /// The user closed the chooser of this setup before.
    Dismissed,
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

/// The chooser of the setup on screen: opened, tried in vain, or dismissed earlier.
#[derive(Debug)]
pub(super) struct Shown {
    setup: Fingerprint,
    /// Tells its end while that is waited for.
    window: Option<Opened>,
    /// The user closed it while a change of the setup had not settled.
    closed: bool,
}

/// Waits for the end of the chooser: whether the user closed it. Never returns when there
/// is none to wait for.
pub(super) async fn ended(shown: &mut Option<Shown>) -> bool {
    match shown.as_mut().and_then(|shown| shown.window.as_mut()) {
        Some(window) => window.closed().await,
        None => std::future::pending().await,
    }
}

impl MatchLoop {
    /// The chooser ended, `by_user` or not. `settled`: no change waits for a look, so its
    /// setup is still on screen.
    pub(super) fn chooser_ended(&mut self, by_user: bool, settled: bool) {
        let Some(shown) = &mut self.shown else {
            return;
        };
        shown.window = None;
        shown.closed = by_user;
        if settled {
            self.dismiss_closed();
        }
    }

    /// A look read the setup: a chooser of another one was not answered, and one that was
    /// closed before the look was, if this is still its setup.
    pub(super) fn chooser_after_look(&mut self) {
        self.shown
            .take_if(|shown| Some(&shown.setup) != self.last.as_ref());
        self.dismiss_closed();
    }

    /// A look is due, but a trial holds it back: what that would tell about the
    /// chooser is read here, as the setup may be back before the trial ends.
    pub(super) async fn chooser_while_look_waits(&mut self) {
        if self.shown.is_none() {
            return;
        }
        let on_screen = self.applies.setup_on_screen().await;
        let Some(shown) = &mut self.shown else {
            return;
        };
        match on_screen {
            Some(setup) if setup == shown.setup => self.dismiss_closed(),
            Some(_) => {
                // Its setup went away. If it is back when the trial ends, that is a new
                // appearance, which a look at a changed lid would not see.
                let setup = shown.setup.clone();
                self.shown = None;
                self.held.get_or_insert(Held {
                    setup,
                    failed: false,
                });
            }
            None => {
                // In doubt it was not answered, and no second one is opened either.
                shown.window = None;
                shown.closed = false;
            }
        }
    }

    fn dismiss_closed(&mut self) {
        if let Some(shown) = &mut self.shown
            && std::mem::take(&mut shown.closed)
        {
            tracing::debug!("the user closed the chooser of this setup");
            self.dismissed.insert(shown.setup.clone());
        }
    }

    /// The setup got a layout: a chooser closed before that, or one still open, does not
    /// keep the next one from opening when the setup appears again.
    pub(super) fn forget_dismissed(&mut self, setup: &Fingerprint) {
        self.dismissed.remove(setup);
        if let Some(shown) = self.shown.as_mut().filter(|shown| shown.setup == *setup) {
            shown.window = None;
            shown.closed = false;
        }
    }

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
        if self.shown.as_ref().is_some_and(|s| s.setup == *setup) {
            return Offer::Had;
        }
        let shown = |window| {
            Some(Shown {
                setup: setup.clone(),
                window,
                closed: false,
            })
        };
        if self.dismissed.contains(setup) {
            tracing::info!(
                "the chooser of this setup was closed before, so it is not opened again; \
                 `crabrandr chooser` opens it"
            );
            self.shown = shown(None);
            return Offer::Dismissed;
        }
        let (paused, trial) = (self.applies.paused(), self.applies.trial_running());
        if paused || trial {
            self.held = Some(Held {
                setup: setup.clone(),
                failed,
            });
            return if paused { Offer::Held } else { Offer::Trial };
        }
        match chooser.open() {
            Ok(window) => {
                self.shown = shown(Some(window));
                tracing::info!("opened the chooser");
                Offer::Opened
            }
            Err(why) => {
                // Noted too: no look at the same setup tries, and says, it again.
                self.shown = shown(None);
                tracing::warn!(%why, "cannot open the chooser");
                Offer::None
            }
        }
    }
}
