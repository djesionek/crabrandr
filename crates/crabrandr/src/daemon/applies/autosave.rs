//! Layouts made outside the daemon (SPEC §7 case 10, R-PROF-7): an `xrandr` or ARandR run
//! by hand while the daemon runs. With `auto_save` such a layout is saved as the profile of
//! the setup, as an apply the user asked for would be.
//!
//! # What counts as made outside
//!
//! The daemon cannot tell from the display's events who caused a change, so it goes by what
//! is on screen. It keeps the layout it last knew to be there ([`Worker::known`]): after
//! every engine call that touched the display (an apply of any kind through
//! [`Watched`](crate::daemon::link::Watched): a client's apply, a trial, its confirmation or
//! revert, the daemon's own apply, the recovery, the rescue of a dark screen; or a hook,
//! which may run `xrandr` too) it reads the layout anew. So nothing the daemon put on screen
//! (an unconfirmed trial's layout included) ever differs from what it knows. A layout that
//! differs, on the same setup, was made by someone else.
//!
//! A look at a setup other than the one known, a look after a monitor came or went (even
//! one that came back on the same setup and got nothing applied), or the first look after
//! connecting, takes the layout on screen as the one known: what a monitor plugged in or
//! out leaves on screen was not made by the user, nor is a layout found at start.
//!
//! # When it is saved
//!
//! Only once it has stayed: the match-and-apply loop checks after a burst of changes in
//! which no monitor came or went has settled
//! ([`Applies::external_candidate`](super::Applies::external_candidate)), and saves only if
//! the same layout is still on screen, with no change reported in between, `debounce_ms`
//! later ([`Applies::save_external`](super::Applies::save_external)). So an `xrandr` run
//! output by output is not saved half-way, unless it waits `debounce_ms` twice over
//! between two steps.
//!
//! Nothing is saved, and the layout is taken as known so that it is not looked at again,
//! when `auto_save` is off, when no output is lit or an enabled output shows a mode it does
//! not offer, or while paused ([`SAVE_WHILE_PAUSED`]). Nothing is saved, and the layout
//! is left as it is, while a trial runs or its revert is pending. Saving goes through
//! [`Engine::save_current_automatically`](crate::engine::Engine::save_current_automatically),
//! as `crabrandr save` but counting no choice of the user's (R-PROF-9): it
//! saves nothing while a record of an apply is in place, while a profile file cannot be
//! read, or when the setup has several profiles and the preferred one cannot be followed
//! (R-PROF-7, R-PROF-9); otherwise it replaces the layout of the setup's preferred profile,
//! or creates one. A layout that could not be saved is taken as known too and not retried:
//! the next change is tried.
//!
//! Being conservative is the rule throughout: when the daemon cannot tell what is on
//! screen, it takes what it finds next as known and saves nothing.

use std::collections::BTreeMap;

use crabrandr_core::{
    lid::{LidReading, LidState},
    model::{Connection, ConnectorName, Fingerprint, Output, OutputConfig},
};

use super::Worker;
use crate::engine::SaveKind;

/// Whether a layout made outside the daemon is saved when it was seen while the daemon was
/// paused (R-DMN-5).
///
/// Decided (SPEC §1, was Q7): no, pause means "hands off". A change seen while paused (an
/// event of its burst came while paused, or the daemon was paused when it settled or when
/// it would have been saved) is taken as known and never saved, neither then nor on
/// `resume`. A look made while
/// paused takes the layout on screen as known too, and so does `resume`
/// ([`Applies::note_resumed`](super::Applies::note_resumed)): a change made while paused
/// may be read only after it.
pub(crate) const SAVE_WHILE_PAUSED: bool = false;

/// A layout on screen: the setup's fingerprint and what each connected output shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Screen {
    fingerprint: Fingerprint,
    layout: BTreeMap<ConnectorName, OutputConfig>,
}

impl Screen {
    /// The fingerprint of the setup.
    pub(crate) fn fingerprint(&self) -> Fingerprint {
        self.fingerprint.clone()
    }
}

/// What became of a layout made outside the daemon
/// ([`Applies::save_external`](super::Applies::save_external)).
///
/// [`Applies::save_external`]: super::Applies::save_external
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code, reason = "what it holds is for the tests"))]
pub(crate) enum External {
    /// It is not one: the daemon knows the layout on screen, or the screen changed since,
    /// or cannot be read, or a trial runs.
    Nothing,
    /// Taken as known without saving it, for this reason.
    Ignored(Ignored),
    /// Saved into this profile.
    Saved { profile: String, kind: SaveKind },
    /// Saving it failed or was refused; nothing was saved.
    NotSaved(String),
}

/// Why a layout made outside the daemon was not saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ignored {
    Paused,
    AutoSaveOff,
    /// No output is lit, or an output shows a mode it does not offer.
    Unsaveable(&'static str),
}

impl Worker {
    /// The layout on screen now; `None` without a connection, or when it cannot be read.
    fn screen(&mut self) -> Option<(Screen, Vec<Output>, Option<LidReading>)> {
        let backend = self.backend.as_deref()?;
        let outputs = backend.query().ok()?;
        let lid = (self.lid)();
        let fingerprint = self.engine.fingerprint_of(&outputs, lid)?;
        let layout = outputs
            .iter()
            .filter(|output| output.connection == Connection::Connected)
            .map(|output| (output.connector.clone(), output.current))
            .collect();
        Some((
            Screen {
                fingerprint,
                layout,
            },
            outputs,
            lid,
        ))
    }

    /// Takes the layout on screen as the one the daemon knows: after the daemon touched
    /// the display. Unknown when it cannot be read.
    pub(super) fn note_screen(&mut self) {
        self.known = self.screen().map(|(screen, ..)| screen);
    }

    /// After a look at the setup: a setup other than the one known, or none known, makes
    /// the layout on screen the one known; so does a look made whatever the setup
    /// (`always`: after a monitor came or went, even when it came back on the same setup
    /// and nothing was applied), and a look while paused, unless [`SAVE_WHILE_PAUSED`].
    pub(super) fn note_after_look(
        &mut self,
        setup: Option<&Fingerprint>,
        always: bool,
        paused: bool,
    ) {
        let other = match (&self.known, setup) {
            (Some(known), Some(setup)) => known.fingerprint != *setup,
            _ => true,
        };
        if other || always || (paused && !SAVE_WHILE_PAUSED) {
            self.note_screen();
        }
    }

    /// The first half of [`Applies::external_candidate`](super::Applies::external_candidate).
    pub(super) fn external_candidate(&mut self, paused: bool) -> Option<Screen> {
        if self.engine.trial_deadline().is_some() || self.revert_pending {
            return None;
        }
        let (screen, ..) = self.screen()?;
        match &self.known {
            Some(known) if *known == screen => None,
            Some(known) if known.fingerprint == screen.fingerprint => {
                if paused && !SAVE_WHILE_PAUSED {
                    tracing::info!(
                        "the layout was changed outside crabrandr while paused; not saved"
                    );
                    self.known = Some(screen);
                    return None;
                }
                Some(screen)
            }
            // Another setup, or nothing known: nobody's layout to save.
            _ => {
                self.known = Some(screen);
                None
            }
        }
    }

    /// The second half of [`Applies::save_external`](super::Applies::save_external).
    pub(super) fn save_external(&mut self, candidate: &Screen, paused: bool) -> External {
        if self.engine.trial_deadline().is_some() || self.revert_pending {
            return External::Nothing;
        }
        let Some((screen, outputs, lid)) = self.screen() else {
            return External::Nothing;
        };
        // Changed again since (a change reported later is checked on its own), or the
        // daemon put something on screen since, or took the layout as known.
        if screen != *candidate
            || self
                .known
                .as_ref()
                .is_none_or(|known| *known == screen || known.fingerprint != screen.fingerprint)
        {
            return External::Nothing;
        }
        self.known = Some(screen);
        let ignored = if paused && !SAVE_WHILE_PAUSED {
            Some(Ignored::Paused)
        } else if !self.engine.auto_save() {
            Some(Ignored::AutoSaveOff)
        } else {
            unsaveable(&outputs, lid).map(Ignored::Unsaveable)
        };
        if let Some(ignored) = ignored {
            tracing::info!(
                ?ignored,
                "the layout was changed outside crabrandr; not saved"
            );
            return External::Ignored(ignored);
        }
        match self.engine.save_current_automatically(&outputs, lid) {
            Ok(saved) => {
                tracing::info!(
                    profile = %saved.profile,
                    result = ?saved.result,
                    "saved the layout changed outside crabrandr as the profile of the setup"
                );
                External::Saved {
                    profile: saved.profile,
                    kind: saved.result,
                }
            }
            Err(error) => {
                let message = error.to_string();
                tracing::warn!(%message, "the layout was changed outside crabrandr; not saved");
                External::NotSaved(message)
            }
        }
    }
}

/// Why the layout `outputs` show is no layout to save; `None` if it is one. No output may
/// be lit (an internal panel behind a closed lid does not count while an external output
/// offers a mode, as in SPEC §7 case 7), and every enabled output must show a mode it
/// offers.
pub(crate) fn unsaveable(outputs: &[Output], lid: Option<LidReading>) -> Option<&'static str> {
    let connected: Vec<&Output> = outputs
        .iter()
        .filter(|output| output.connection == Connection::Connected)
        .collect();
    let lid_closed = lid == Some(LidReading::Lid(LidState::Closed));
    let external_available = connected.iter().any(|output| {
        !output.connector.is_internal()
            && (output.preferred_mode.is_some() || !output.modes.is_empty())
    });
    let lit = connected.iter().any(|output| {
        output.current.is_enabled()
            && !(lid_closed && external_available && output.connector.is_internal())
    });
    if !lit {
        return Some("no output is lit");
    }
    let unoffered = connected.iter().any(|output| {
        output
            .current
            .settings()
            .is_some_and(|settings| !output.offers(&settings.mode))
    });
    if unoffered {
        return Some("an output shows a mode it does not offer");
    }
    None
}
