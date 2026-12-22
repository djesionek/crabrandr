//! What the apply path and the match-and-apply loop tell the window manager task
//! ([`WmLoop`](super::WmLoop)): the display is changing, so what the window manager shows
//! may not be recorded until a restore has run (R-WM-2).
//!
//! The snapshot tracker lives here, behind a lock, so that it is suspended the moment a
//! change is known, from whatever thread knows it. In particular every apply suspends it
//! before it touches the display: the daemon applies through a backend wrapped by
//! [`Watched`], so no apply path (a client's, the daemon's own, a trial, its revert, the
//! recovery) can leave it out.
//!
//! It also keeps who may still move windows: a paused daemon moves none (R-DMN-5), except
//! in the restore that belongs to an apply the user asked for.
//!
//! And it counts the daemon's touches of the display: every apply through [`Watched`] and
//! every hook run through [`Touching`] (a hook may change the layout too). The apply path
//! uses the count to tell its own changes from changes made outside the daemon (SPEC §7
//! case 10, see `applies::autosave`).

use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crabrandr_core::{
    backend::{ApplyError, BackendError, DisplayBackend, EventReceiver},
    model::{Capabilities, ConnectorName, Fingerprint, Output, ResolvedLayout},
    wm::{WmEvent, snapshot::SnapshotTracker},
};
use tokio::{sync::Notify, time::Instant};

use super::PauseState;
use crate::hooks::{CommandSpec, ProcessResult, ProcessRunner};

/// A handle to what the daemon and its window manager task share. Cloning gives another
/// handle to the same one.
#[derive(Clone)]
pub(super) struct WmLink(Arc<Shared>);

struct Shared {
    tracker: Mutex<SnapshotTracker>,
    /// When the display was last changed or reported a change.
    changed: Mutex<Option<Instant>>,
    wake: Notify,
    pause: PauseState,
    owed: Mutex<Owed>,
    /// How often the daemon touched the display: applies and hooks.
    touches: AtomicU64,
}

/// What decides whether the next restore may move windows.
#[derive(Default)]
struct Owed {
    /// The apply under way is one the daemon starts by itself.
    automatic: bool,
    /// The restore of an apply the user asked for is still to run.
    asked: Asked,
    /// Nothing may be moved for what suspended the tracker: it was seen, or its restore
    /// was due, while paused.
    hands_off: bool,
    /// The match-and-apply loop has looked at the setup once.
    looked: bool,
    /// An apply that failed is to be tried again: its restore waits for the last try.
    trying: bool,
}

#[derive(Default)]
enum Asked {
    #[default]
    None,
    /// Applied; the setup it was applied to is not noted yet.
    Unplaced,
    /// Applied to the setup with this fingerprint.
    On(Fingerprint),
}

/// While it lives, applies are the daemon's own.
pub(super) struct Automatically {
    link: WmLink,
    before: bool,
}

impl Drop for Automatically {
    fn drop(&mut self) {
        self.link.owed().automatic = self.before;
    }
}

impl WmLink {
    pub(super) fn new(pause: PauseState) -> Self {
        Self(Arc::new(Shared {
            tracker: Mutex::default(),
            changed: Mutex::default(),
            wake: Notify::new(),
            pause,
            owed: Mutex::default(),
            touches: AtomicU64::new(0),
        }))
    }

    /// Notes that the daemon is about to change the display, or to run a hook that may.
    pub(super) fn touch(&self) {
        self.0.touches.fetch_add(1, Ordering::SeqCst);
    }

    /// How often the daemon touched the display so far.
    pub(super) fn touches(&self) -> u64 {
        self.0.touches.load(Ordering::SeqCst)
    }

    fn owed(&self) -> MutexGuard<'_, Owed> {
        self.0.owed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn tracker(&self) -> MutexGuard<'_, SnapshotTracker> {
        self.0
            .tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The display reported a change, or changes may have been missed.
    pub(super) fn setup_changed(&self) {
        self.tracker().on_setup_change();
        self.change_seen();
        self.stamp();
        self.poke();
    }

    /// The display is watched anew: changes may have been missed.
    pub(super) fn changes_missed(&self) {
        self.tracker().on_setup_change();
        self.changes_unknown();
        self.stamp();
        self.poke();
    }

    /// Takes in an event of the window manager.
    pub(super) fn wm_event(&self, event: WmEvent) {
        self.tracker().on_wm_event(event);
        match event {
            WmEvent::OutputsChanged => self.change_seen(),
            WmEvent::Resync => self.changes_unknown(),
            _ => {}
        }
    }

    /// A change seen while active may be restored, one seen while paused may not.
    fn change_seen(&self) {
        let paused = self.0.pause.is_paused();
        self.owed().hands_off = paused;
    }

    /// Changes that may have been missed never lift the hands off.
    fn changes_unknown(&self) {
        let paused = self.0.pause.is_paused();
        self.owed().hands_off |= paused;
    }

    pub(super) fn automatically(&self) -> Automatically {
        let before = std::mem::replace(&mut self.owed().automatic, true);
        Automatically {
            link: self.clone(),
            before,
        }
    }

    /// Whether an apply the user asked for still needs [`applied_on`](Self::applied_on).
    pub(super) fn unplaced(&self) -> bool {
        matches!(self.owed().asked, Asked::Unplaced)
    }

    /// Notes the setup the user's apply was made on; `None` if it cannot be told.
    pub(super) fn applied_on(&self, setup: Option<Fingerprint>) {
        self.owed().asked = setup.map_or(Asked::None, Asked::On);
    }

    /// The match-and-apply loop finished a look and saw `setup`. The restore of a user's
    /// apply on another setup is no longer owed.
    pub(super) fn looked(&self, setup: Option<&Fingerprint>) {
        {
            let mut owed = self.owed();
            owed.looked = true;
            if matches!(&owed.asked, Asked::On(on) if setup.is_some_and(|seen| seen != on)) {
                owed.asked = Asked::None;
            }
        }
        self.poke();
    }

    pub(super) fn has_looked(&self) -> bool {
        self.owed().looked
    }

    /// Holds restores back while an apply that failed is to be tried again (R-DMN-1), or
    /// lets them go: one apply leads to one restore.
    pub(super) fn hold_restore(&self, hold: bool) {
        let before = std::mem::replace(&mut self.owed().trying, hold);
        if before && !hold {
            self.poke();
        }
    }

    /// Whether [`hold_restore`](Self::hold_restore) holds restores back.
    pub(super) fn restore_held(&self) -> bool {
        self.owed().trying
    }

    /// Whether a restore for the setup `setup` may move windows now (R-DMN-5): it belongs
    /// to an apply the user asked for, or the daemon is active and was when tracking was
    /// suspended.
    pub(super) fn may_move(&self, setup: &Fingerprint) -> bool {
        let paused = self.0.pause.is_paused();
        let owed = self.owed();
        matches!(&owed.asked, Asked::On(on) if on == setup) || !(paused || owed.hands_off)
    }

    /// [`may_move`](Self::may_move) for a restore that is due now. One the pause refuses
    /// is dropped for good: resuming does not bring it back.
    pub(super) fn claim_move(&self, setup: &Fingerprint) -> bool {
        let may = self.may_move(setup);
        if !may && self.0.pause.is_paused() {
            self.owed().hands_off = true;
        }
        may
    }

    /// A restore finished and tracking resumed: nothing is owed any more.
    pub(super) fn restored(&self) {
        let mut owed = self.owed();
        owed.asked = Asked::None;
        owed.hands_off = false;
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

    fn capabilities(&self) -> Result<BTreeMap<ConnectorName, Capabilities>, BackendError> {
        self.backend.capabilities()
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.link.touch();
        self.link.tracker().on_apply();
        {
            let mut owed = self.link.owed();
            owed.hands_off = false;
            if !owed.automatic {
                owed.asked = Asked::Unplaced;
            }
        }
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

/// The hooks as the daemon runs them: each run counts as a touch of the display, as a
/// hook may change the layout (`xrandr` in a `pre_apply` hook, say).
pub(super) struct Touching {
    pub(super) runner: Box<dyn ProcessRunner>,
    pub(super) link: WmLink,
}

impl ProcessRunner for Touching {
    fn run(&self, spec: &CommandSpec, timeout: Duration) -> io::Result<ProcessResult> {
        self.link.touch();
        self.runner.run(spec, timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::{
        daemon::Events,
        testutil::{extended_resolved, laptop_only},
    };
    use crabrandr_core::model::{Orientation, Reflection, Rotation};

    /// A display that takes a while to apply.
    struct Slow(Box<dyn DisplayBackend>);

    const APPLY: Duration = Duration::from_millis(200);

    impl DisplayBackend for Slow {
        fn query(&self) -> Result<Vec<Output>, BackendError> {
            self.0.query()
        }

        fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
            thread::sleep(APPLY);
            self.0.apply(layout)
        }

        fn subscribe(&self) -> Result<EventReceiver, BackendError> {
            self.0.subscribe()
        }
    }

    #[test]
    fn the_quiet_period_counts_from_the_end_of_a_slow_apply() {
        let link = WmLink::new(PauseState::in_memory(Events::default()));
        let mut display = Watched {
            backend: Box::new(Slow(Box::new(laptop_only().backend()))),
            link: link.clone(),
        };
        let quiet = Duration::from_secs(1);
        let started = Instant::now();
        display.apply(&extended_resolved()).unwrap();
        assert!(link.settled_at(quiet).unwrap() >= started + APPLY + quiet);
    }

    #[test]
    fn the_wrapper_reports_what_the_wrapped_backend_can_do() {
        let able = Capabilities {
            orientations: vec![Orientation {
                rotation: Rotation::Normal,
                reflection: Reflection::Normal,
                scalable: true,
            }],
        };
        let display = laptop_only();
        display.set_capabilities(ConnectorName::new("DP-1"), able.clone());
        let watched = Watched {
            backend: Box::new(display.backend()),
            link: WmLink::new(PauseState::in_memory(Events::default())),
        };
        let got = watched.capabilities().unwrap();
        assert_eq!(got.get(&ConnectorName::new("DP-1")), Some(&able));
    }

    #[tokio::test]
    async fn an_apply_wakes_the_window_manager_task() {
        let link = WmLink::new(PauseState::in_memory(Events::default()));
        let mut display = Watched {
            backend: Box::new(laptop_only().backend()),
            link: link.clone(),
        };
        display.apply(&extended_resolved()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), link.poked())
            .await
            .expect("not woken");
    }

    #[tokio::test]
    async fn an_apply_of_the_daemons_own_ends_hands_off_without_counting_as_the_users() {
        let pause = PauseState::in_memory(Events::default());
        let link = WmLink::new(pause.clone());
        let mut display = Watched {
            backend: Box::new(laptop_only().backend()),
            link: link.clone(),
        };
        let setup = Fingerprint::new("a");
        pause.pause(Duration::ZERO).await.unwrap();
        link.setup_changed();
        pause.resume().unwrap();
        assert!(!link.may_move(&setup), "seen while paused");

        {
            let _automatic = link.automatically();
            display.apply(&extended_resolved()).unwrap();
        }
        assert!(link.may_move(&setup), "resume's own apply");
        assert!(!link.unplaced(), "taken for the user's");
        pause.pause(Duration::ZERO).await.unwrap();
        assert!(!link.may_move(&setup));
    }
}
