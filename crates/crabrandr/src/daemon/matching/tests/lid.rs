//! Lid changes (R-PROF-3, SPEC §7 case 6): a scripted lid source on the daemon's own watcher
//! thread, the fake display, and no event from the display when the lid moves.

use std::sync::mpsc as std_mpsc;

use crabrandr_core::lid::{LidError, LidSource};

use super::*;
use crate::daemon::{LidChanges, LidNudge, RETRY_FIRST, watch_lid};

const CLOSED: LidReading = LidReading::Lid(LidState::Closed);
const OPENED: LidReading = LidReading::Lid(LidState::Open);

/// What the test tells the source to report next.
type Script = std_mpsc::Receiver<Result<LidReading, LidError>>;

struct ScriptedLid {
    state: Arc<Mutex<LidReading>>,
    script: Script,
}

impl LidSource for ScriptedLid {
    fn current(&self) -> Result<LidReading, LidError> {
        Ok(*self.state.lock().unwrap())
    }

    fn wait_for_change(&mut self) -> Result<LidReading, LidError> {
        self.script.recv().unwrap_or(Err(LidError::Stopped))
    }
}

/// The test's end of a [`ScriptedLid`] that is being watched.
pub(super) struct Lid {
    state: Arc<Mutex<LidReading>>,
    script: std_mpsc::Sender<Result<LidReading, LidError>>,
    /// Tells when the watcher thread has passed a change on, so no virtual time passes
    /// before the loop can see it.
    probe: LidChanges,
}

impl Lid {
    /// Watches a lid that is open, and has `config` read it.
    pub(super) fn open(config: &mut DisplayConfig) -> (Self, LidChanges) {
        let state = Arc::new(Mutex::new(OPENED));
        let (script, receiver) = std_mpsc::channel();
        let source = ScriptedLid {
            state: state.clone(),
            script: receiver,
        };
        let read = state.clone();
        config.lid = Box::new(move || Some(*read.lock().unwrap()));
        let mut source = Some(source);
        let changes = watch_lid(
            true,
            move || source.take().ok_or(LidError::Stopped),
            LidNudge::default(),
        )
        .expect("watched");
        let lid = Self {
            state,
            script,
            probe: changes.clone(),
        };
        (lid, changes)
    }

    pub(super) fn set(&mut self, reading: LidReading) {
        *self.state.lock().unwrap() = reading;
        self.script.send(Ok(reading)).unwrap();
        let started = std::time::Instant::now();
        while !self.probe.has_changed().expect("the watcher runs") {
            assert!(
                started.elapsed() < HANG_GUARD,
                "the change was not passed on"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        self.probe.mark_unchanged();
    }
}

async fn start(config: DisplayConfig, lid: LidChanges) -> Daemon {
    Daemon::start_watching(config, Some(lid)).await
}

/// The external monitor alone, the panel off.
fn lid_closed_layout() -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, OutputConfig::Disabled),
            (external_monitor(), enabled(0, true)),
        ]
        .into(),
    }
}

fn lid_closed_resolved() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [(ConnectorName::new("DP-1"), enabled(0, true))].into(),
    }
}

/// The docked setup's two profiles: lid open ([`extended`]) and lid closed.
fn save_docked(dir: &TempDir) -> (String, String) {
    let open = save_profile(dir, &laptop_only(), extended());
    let closed = save_profile_with(dir, &laptop_only(), lid_closed_layout(), Some(CLOSED));
    assert_ne!(open, closed);
    (open, closed)
}

#[test]
fn closing_the_lid_while_docked_selects_its_own_profile_after_the_debounce() {
    let dir = TempDir::new();
    let (open, closed) = save_docked(&dir);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    let (mut lid, changes) = Lid::open(&mut config);
    in_virtual_time(async {
        let mut daemon = start(config, changes).await;
        daemon.applied(&open).await;
        daemon.no_apply().await;
        let before = display.applied().len();

        lid.set(CLOSED);
        tokio::time::sleep(DEBOUNCE - POLL).await;
        assert_eq!(display.applied().len(), before, "not before it settled");
        daemon.applied(&closed).await;
        assert!(shows(&display, &lid_closed_resolved()));
        daemon.no_apply().await;

        lid.set(OPENED);
        daemon.applied(&open).await;
        assert!(shows(&display, &extended_resolved()));
    });
}

#[test]
fn a_lid_closing_inside_the_stay_window_of_a_change_by_hand_saves_nothing() {
    let dir = TempDir::new();
    let (open, closed) = save_docked(&dir);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    let (mut lid, changes) = Lid::open(&mut config);
    let profiles = || crabrandr_core::store::ProfileStore::new(dir.path().join("config"));
    in_virtual_time(async {
        let mut daemon = start(config, changes).await;
        daemon.applied(&open).await;
        daemon.no_apply().await;

        // A layout by hand has settled but not yet stayed when the lid closes.
        display.backend().apply(&mirrored_resolved()).unwrap();
        let _ = daemon.look().await;
        tokio::time::sleep(DEBOUNCE / 2).await;
        lid.set(CLOSED);
        daemon.applied(&closed).await;
        assert!(shows(&display, &lid_closed_resolved()));
        daemon.no_apply().await;

        tokio::time::sleep(QUIET).await;
        let layout = |name: &str| profiles().profiles().load(name).unwrap().value.layout;
        assert_eq!(layout(&open), extended(), "what was made by hand was saved");
        assert_eq!(layout(&closed), lid_closed_layout());
    });
}

#[test]
fn a_lid_that_flaps_within_the_debounce_applies_nothing() {
    let dir = TempDir::new();
    let (open, _) = save_docked(&dir);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    let (mut lid, changes) = Lid::open(&mut config);
    in_virtual_time(async {
        let mut daemon = start(config, changes).await;
        daemon.applied(&open).await;
        daemon.no_apply().await;
        let before = display.applied().len();
        for _ in 0..3 {
            lid.set(CLOSED);
            tokio::time::sleep(DEBOUNCE / 2).await;
            lid.set(OPENED);
            tokio::time::sleep(DEBOUNCE / 2).await;
        }
        daemon.no_apply().await;
        assert_eq!(display.applied().len(), before);
    });
}

#[test]
fn a_lid_change_while_paused_waits_for_resume() {
    let dir = TempDir::new();
    let (open, closed) = save_docked(&dir);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    let (mut lid, changes) = Lid::open(&mut config);
    in_virtual_time(async {
        let mut daemon = start(config, changes).await;
        daemon.applied(&open).await;
        daemon.no_apply().await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        lid.set(CLOSED);
        daemon.no_apply().await;
        assert!(shows(&display, &extended_resolved()));
        daemon.pause.resume().unwrap();
        daemon.applied(&closed).await;
        assert!(shows(&display, &lid_closed_resolved()));
    });
}

#[test]
fn a_lid_change_during_a_trial_waits_until_the_trial_ends() {
    let dir = TempDir::new();
    let (open, closed) = save_docked(&dir);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    let (mut lid, changes) = Lid::open(&mut config);
    in_virtual_time(async {
        let mut daemon = start(config, changes).await;
        daemon.applied(&open).await;
        daemon.no_apply().await;
        // What is shown already, so neither the trial nor its revert changes an output: the
        // lid change is all that can lead to a look.
        let params = TrialApplyParams {
            target: Target::Layout { layout: extended() },
            timeout_secs: 60,
            expect: None,
        };
        let response = daemon.applies.trial_apply(1, params).await;
        assert!(
            matches!(response, crate::protocol::Response::Ok { .. }),
            "{response:?}"
        );
        lid.set(CLOSED);
        daemon.quiet().await;
        assert!(shows(&display, &extended_resolved()));
        tokio::time::sleep(Duration::from_secs(60)).await;
        daemon.applied(&closed).await;
        assert!(shows(&display, &lid_closed_resolved()));
    });
}

#[test]
fn closing_the_lid_with_nothing_else_connected_leaves_the_panel_lit() {
    let dir = TempDir::new();
    let display = panel_only();
    let mut config = display_config(dir.path(), &display);
    let (mut lid, changes) = Lid::open(&mut config);
    in_virtual_time(async {
        let mut daemon = start(config, changes).await;
        daemon.no_apply_after_one().await;
        lid.set(CLOSED);
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::Unknown { .. })), "{look:?}");
        daemon.no_apply().await;
        assert!(shows(&display, &full_panel_resolved()));
        assert!(display.applied().is_empty());
    });
}

#[test]
fn a_lid_source_that_fails_or_stops_does_not_stop_the_loop() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    let (lid, changes) = Lid::open(&mut config);
    let Lid {
        state,
        script,
        mut probe,
    } = lid;
    // A failure is retried, after a wait: the change after it still arrives.
    let failed = std::time::Instant::now();
    script
        .send(Err(LidError::Unavailable("gone".to_owned())))
        .unwrap();
    let mut lid = Lid {
        state,
        script,
        probe: probe.clone(),
    };
    lid.set(OPENED);
    assert!(failed.elapsed() >= RETRY_FIRST, "tried again at once");
    probe.mark_unchanged();
    drop(lid);
    // The script's end stops the source, which closes the changes.
    let started = std::time::Instant::now();
    while probe.has_changed().is_ok() {
        assert!(started.elapsed() < HANG_GUARD, "the watcher did not end");
        std::thread::sleep(Duration::from_millis(1));
    }
    in_virtual_time(async {
        let mut daemon = start(config, changes).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        display.disconnect(&ConnectorName::new("DP-1"));
        daemon.applied(&profiles.alone).await;
    });
}

#[test]
fn nothing_is_watched_without_lid_awareness() {
    let unaware = watch_lid::<ScriptedLid>(
        false,
        || panic!("the lid source is not even opened"),
        LidNudge::default(),
    );
    assert!(unaware.is_none());
}
