//! What the apply path and the match-and-apply loop tell the window manager task
//! ([`WmLoop`](super::WmLoop)): the display is changing, so what the window manager shows
//! may not be recorded until a restore has run (R-WM-2).
//!
//! The snapshot tracker lives here, behind a lock, so that it is suspended the moment a
//! change is known, from whatever thread knows it. In particular every apply suspends it
//! before it touches the display: the daemon applies through a backend wrapped by
//! [`Watched`], so no apply path (a client's, the daemon's own, a trial, its revert, the
//! recovery) can leave it out.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use crabrandr_core::{
    backend::{ApplyError, BackendError, DisplayBackend, EventReceiver},
    model::{Output, ResolvedLayout},
    wm::snapshot::SnapshotTracker,
};
use tokio::{sync::Notify, time::Instant};

/// A handle to what the daemon and its window manager task share. Cloning gives another
/// handle to the same one.
#[derive(Clone, Default)]
pub(super) struct WmLink(Arc<Shared>);

#[derive(Default)]
struct Shared {
    tracker: Mutex<SnapshotTracker>,
    /// When the display was last changed or reported a change.
    changed: Mutex<Option<Instant>>,
    wake: Notify,
}

impl WmLink {
    pub(super) fn tracker(&self) -> MutexGuard<'_, SnapshotTracker> {
        self.0
            .tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The display reported a change, or changes may have been missed.
    pub(super) fn setup_changed(&self) {
        self.tracker().on_setup_change();
        self.stamp();
        self.poke();
    }

    /// Wakes the window manager task to look again: a restore may be due now.
    pub(super) fn poke(&self) {
        self.0.wake.notify_one();
    }

    pub(super) async fn poked(&self) {
        self.0.wake.notified().await;
    }

    /// When the display counts as settled: `quiet` after its last change.
    pub(super) fn settled_at(&self, quiet: Duration) -> Option<Instant> {
        let changed = *self
            .0
            .changed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        changed.map(|at| at + quiet)
    }

    fn stamp(&self) {
        *self
            .0
            .changed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }
}

/// The display as the daemon applies to it: every apply suspends the snapshot tracker.
pub(super) struct Watched {
    pub(super) backend: Box<dyn DisplayBackend>,
    pub(super) link: WmLink,
}

impl DisplayBackend for Watched {
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        self.backend.query()
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.link.tracker().on_apply();
        self.link.stamp();
        let result = self.backend.apply(layout);
        // The quiet period counts from the end of the apply.
        self.link.stamp();
        self.link.poke();
        result
    }

    fn subscribe(&self) -> Result<EventReceiver, BackendError> {
        self.backend.subscribe()
    }
}
