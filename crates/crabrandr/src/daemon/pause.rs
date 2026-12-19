//! The paused flag (R-DMN-5).
//!
//! While paused, the daemon still notices display changes but applies nothing on its own.
//! The match-and-apply loop (M2-05) asks [`PauseFlag::is_paused`] before it applies; this
//! module only owns the state. It is not saved: a restarted daemon starts active (SPEC
//! R-DMN-5).

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// A shared handle to the paused state. Cloning gives another handle to the same state.
#[derive(Clone, Default)]
pub struct PauseFlag(Arc<AtomicBool>);

impl PauseFlag {
    /// Whether automatic applying is switched off.
    pub fn is_paused(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Sets the state and says whether it changed.
    pub(super) fn set(&self, paused: bool) -> bool {
        self.0.swap(paused, Ordering::SeqCst) != paused
    }
}
