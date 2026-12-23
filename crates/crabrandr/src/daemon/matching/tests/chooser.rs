//! When the chooser is opened (R-DMN-2, SPEC §7 case 5), with a fake in the place of the
//! process.

use crabrandr_core::{config::OnUnknownSetup, preset::Preset, store::ProfileStore};

use super::*;
use crate::{
    chooser::{OpenChooser, Opened},
    engine::NoLayout,
};

/// Counts the choosers asked for; `broken` ones cannot be opened. The one opened last stays
/// open until the test ends it.
#[derive(Debug, Default)]
pub(super) struct FakeChooser {
    asked: AtomicUsize,
    last: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    broken: bool,
}

impl OpenChooser for FakeChooser {
    fn open(&self) -> Result<Opened, String> {
        self.asked.fetch_add(1, SeqCst);
        if self.broken {
            return Err("there is no display".to_owned());
        }
        let (ended, end) = tokio::sync::oneshot::channel();
        *self.last.lock().unwrap() = Some(ended);
        Ok(Opened::new(end))
    }
}

impl FakeChooser {
    pub(super) fn asked(&self) -> usize {
        self.asked.load(SeqCst)
    }

    /// The user closes it, or chose in it.
    pub(super) fn close(&self) {
        let last = self.last.lock().unwrap().take();
        // The loop may have stopped listening.
        let _ = last.expect("a chooser is open").send(());
    }

    fn crash(&self) {
        assert!(self.last.lock().unwrap().take().is_some());
    }
}

fn config(dir: &TempDir, display: &FakeDisplay, on_unknown: OnUnknownSetup) -> DisplayConfig {
    let mut config = display_config(dir.path(), display);
    config.settings.on_unknown_setup = on_unknown;
    config
}

pub(super) async fn start(
    dir: &TempDir,
    display: &FakeDisplay,
    on_unknown: OnUnknownSetup,
    paused: bool,
) -> (Daemon, Arc<FakeChooser>) {
    let chooser = Arc::new(FakeChooser::default());
    let events = Events::default();
    let pause = PauseState::in_memory(events.clone());
    if paused {
        pause.pause(PAUSE_WAIT).await.unwrap();
    }
    let config = config(dir, display, on_unknown);
    let daemon = Daemon::launch(config, pause, events, None, Some(chooser.clone())).await;
    (daemon, chooser)
}

fn dp1() -> ConnectorName {
    ConnectorName::new("DP-1")
}

/// Takes looks until none comes for [`QUIET`].
pub(super) async fn settle(daemon: &mut Daemon) {
    while tokio::time::timeout(QUIET, daemon.looks.recv())
        .await
        .is_ok()
    {}
}

async fn replug(daemon: &mut Daemon, display: &FakeDisplay, monitor: Output) {
    display.disconnect(&monitor.connector);
    settle(daemon).await;
    display.connect(monitor);
    settle(daemon).await;
}

/// Looks at the same setup again: the monitor goes and is back before that settles.
async fn bounce(daemon: &mut Daemon, display: &FakeDisplay) {
    for _ in 0..3 {
        display.disconnect(&dp1());
        tokio::time::sleep(DEBOUNCE / 5).await;
        display.connect(monitor_1());
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::Unknown { .. })), "{look:?}");
    }
    settle(daemon).await;
}

/// A daemon on the docked setup, which has no profile, with its chooser open. The panel
/// alone has a profile, so only the dock asks for choosers.
async fn docked(dir: &TempDir, display: &FakeDisplay) -> (Daemon, Arc<FakeChooser>) {
    save_profile(dir, &panel_only(), small_panel());
    let (mut daemon, chooser) = start(dir, display, OnUnknownSetup::Chooser, false).await;
    settle(&mut daemon).await;
    assert_eq!(chooser.asked(), 1);
    (daemon, chooser)
}

#[test]
fn a_chooser_still_open_when_the_setup_changed_is_offered_again() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (mut daemon, chooser) = docked(&dir, &display).await;
        for asked in 2..4 {
            replug(&mut daemon, &display, monitor_1()).await;
            assert_eq!(chooser.asked(), asked);
        }
        // An answer, at last.
        chooser.close();
        settle(&mut daemon).await;
        replug(&mut daemon, &display, monitor_1()).await;
        assert_eq!(chooser.asked(), 3);
    });
}

#[test]
fn a_chooser_closed_only_after_the_setup_changed_was_not_answered() {
    // Before that change settled, and after.
    for settled in [false, true] {
        let dir = TempDir::new();
        let display = laptop_only();
        in_virtual_time(async {
            let (mut daemon, chooser) = docked(&dir, &display).await;
            display.disconnect(&dp1());
            if settled {
                settle(&mut daemon).await;
            } else {
                tokio::time::sleep(DEBOUNCE / 2).await;
            }
            chooser.close();
            settle(&mut daemon).await;
            display.connect(monitor_1());
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), 2, "settled: {settled}");
        });
    }
}

#[test]
fn a_chooser_closed_during_a_change_that_ends_where_it_began_was_answered() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (mut daemon, chooser) = docked(&dir, &display).await;
        display.disconnect(&dp1());
        tokio::time::sleep(DEBOUNCE / 5).await;
        chooser.close();
        tokio::time::sleep(DEBOUNCE / 5).await;
        display.connect(monitor_1());
        settle(&mut daemon).await;
        replug(&mut daemon, &display, monitor_1()).await;
        assert_eq!(chooser.asked(), 1);
    });
}

#[test]
fn looks_at_an_unchanged_setup_never_open_a_second_chooser() {
    #[derive(Debug)]
    enum Was {
        Open,
        Closed,
        Crashed,
        /// The setup got a layout that is not saved, so it has no profile still.
        Chosen,
    }
    for was in [Was::Open, Was::Closed, Was::Crashed, Was::Chosen] {
        let dir = TempDir::new();
        let display = laptop_only();
        in_virtual_time(async {
            let (mut daemon, chooser) = docked(&dir, &display).await;
            match was {
                Was::Open => {}
                Was::Closed => chooser.close(),
                Was::Crashed => chooser.crash(),
                Was::Chosen => {
                    pick(&daemon, Pick::Unsaved).await;
                    chooser.close();
                }
            }
            settle(&mut daemon).await;
            bounce(&mut daemon, &display).await;
            assert_eq!(chooser.asked(), 1, "{was:?}");
        });
    }
}

#[test]
fn a_chooser_that_crashed_is_offered_again_only_when_the_setup_appears_again() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (mut daemon, chooser) = docked(&dir, &display).await;
        for asked in 2..4 {
            chooser.crash();
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), asked - 1);
            replug(&mut daemon, &display, monitor_1()).await;
            assert_eq!(chooser.asked(), asked);
        }
    });
}

/// The case of the report: docked with a profile, and closing the lid gives a setup without
/// one, whose chooser nobody sees.
#[test]
fn the_chooser_nobody_saw_opens_again_when_the_lid_is_closed_again() {
    let dir = TempDir::new();
    save_profile(&dir, &laptop_only(), extended());
    let display = laptop_only();
    let mut config = config(&dir, &display, OnUnknownSetup::Chooser);
    let (mut lid, changes) = super::lid::Lid::open(&mut config);
    let closed = LidReading::Lid(LidState::Closed);
    in_virtual_time(async {
        let chooser = Arc::new(FakeChooser::default());
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        let opener = Some(chooser.clone() as Arc<dyn OpenChooser>);
        let mut daemon = Daemon::launch(config, pause, events, Some(changes), opener).await;
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 0);
        for asked in 1..3 {
            lid.set(closed);
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), asked);
            lid.set(LidReading::Lid(LidState::Open));
            settle(&mut daemon).await;
        }
        lid.set(closed);
        settle(&mut daemon).await;
        chooser.close();
        settle(&mut daemon).await;
        lid.set(LidReading::Lid(LidState::Open));
        settle(&mut daemon).await;
        lid.set(closed);
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 3);
    });
}

/// A pause holds back the chooser offered again, too, and a dismissed one stays so.
#[test]
fn a_setup_that_appears_again_while_paused_gets_the_chooser_at_resume_unless_dismissed() {
    for dismissed in [false, true] {
        let dir = TempDir::new();
        let display = laptop_only();
        in_virtual_time(async {
            let (mut daemon, chooser) = docked(&dir, &display).await;
            if dismissed {
                chooser.close();
                settle(&mut daemon).await;
            }
            daemon.pause.pause(PAUSE_WAIT).await.unwrap();
            replug(&mut daemon, &display, monitor_1()).await;
            assert_eq!(chooser.asked(), 1);
            daemon.pause.resume().unwrap();
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), if dismissed { 1 } else { 2 });
        });
    }
}

#[test]
fn a_dismissed_chooser_is_said_once_each_time_the_setup_appears() {
    let (log, _guard) = super::unknown::Logs::capture();
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (mut daemon, chooser) = docked(&dir, &display).await;
        let said = || {
            let lines = log.lines_with("`crabrandr chooser`");
            assert!(lines.iter().all(|line| line.contains("INFO")), "{lines:?}");
            lines.len()
        };
        chooser.close();
        settle(&mut daemon).await;
        bounce(&mut daemon, &display).await;
        assert_eq!(said(), 0, "the setup never went away");
        for times in 1..3 {
            replug(&mut daemon, &display, monitor_1()).await;
            bounce(&mut daemon, &display).await;
            assert_eq!(said(), times);
        }
        assert_eq!(chooser.asked(), 1);
    });
}

#[test]
fn an_unknown_setup_gets_the_chooser_once_however_often_it_is_looked_at() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::Unknown { .. })), "{look:?}");
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 1);
        assert!(display.applied().is_empty());
        chooser.close();
        settle(&mut daemon).await;

        // The panel alone is another unknown setup; the docked one had its chooser.
        display.disconnect(&dp1());
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 2);
        chooser.close();
        settle(&mut daemon).await;
        display.connect(monitor_1());
        settle(&mut daemon).await;
        replug(&mut daemon, &display, monitor_1()).await;
        assert_eq!(chooser.asked(), 2);
    });
}

#[test]
fn a_setup_that_had_a_layout_in_between_gets_the_chooser_again() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 1);
        chooser.close();
        settle(&mut daemon).await;

        // What the chooser's pick does: a profile for this setup.
        let name = save_profile(&dir, &laptop_only(), extended());
        replug(&mut daemon, &display, monitor_1()).await;
        assert!(shows(&display, &extended_resolved()));

        ProfileStore::new(dir.path().join("config"))
            .profiles()
            .delete(&name)
            .unwrap();
        display.disconnect(&dp1());
        settle(&mut daemon).await;
        // Without the choosers of the panel alone.
        let before = chooser.asked();
        display.connect(monitor_1());
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), before + 1);
    });
}

#[test]
fn a_profile_whose_mode_is_gone_gets_the_chooser_once() {
    let dir = TempDir::new();
    save_profile(&dir, &laptop_only(), extended());
    let mut lesser = monitor_1();
    lesser.modes = vec![mode(1280, 720)];
    lesser.preferred_mode = Some(mode(1280, 720));
    let display = FakeDisplay::new([panel(), lesser.clone()]);
    in_virtual_time(async {
        let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
        let look = daemon.look().await;
        assert!(
            matches!(
                look,
                Ok(Matched::Unknown {
                    fallback: NoLayout::NoChooser,
                    ..
                })
            ),
            "{look:?}"
        );
        assert_eq!(chooser.asked(), 1);
        chooser.close();
        settle(&mut daemon).await;
        // The same failure again. The panel alone has no profile, so it gets one too.
        replug(&mut daemon, &display, lesser.clone()).await;
        assert_eq!(chooser.asked(), 2);
    });
}

#[test]
fn a_failed_apply_gets_the_chooser_once_and_not_again_with_the_next_failure() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    let fail = || display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
    fail();
    in_virtual_time(async {
        let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
        let look = daemon.look().await;
        assert!(look.is_err(), "{look:?}");
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 1);
        chooser.close();
        settle(&mut daemon).await;

        // The panel alone applies; back on the dock it fails once more.
        display.disconnect(&dp1());
        daemon.applied(&profiles.alone).await;
        settle(&mut daemon).await;
        fail();
        display.connect(monitor_1());
        let look = daemon.look().await;
        assert!(look.is_err(), "{look:?}");
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 1);
    });
}

#[test]
fn no_chooser_is_opened_for_the_other_values_of_on_unknown_setup() {
    for on_unknown in [
        OnUnknownSetup::Nothing,
        OnUnknownSetup::Preset(Preset::ExtendLeft),
    ] {
        // An unknown setup.
        let dir = TempDir::new();
        let display = laptop_only();
        in_virtual_time(async {
            let (mut daemon, chooser) = start(&dir, &display, on_unknown.clone(), false).await;
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), 0, "{on_unknown:?}");
        });

        // A failed profile.
        let dir = TempDir::new();
        save_profiles(&dir);
        let display = laptop_only();
        display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
        in_virtual_time(async {
            let (mut daemon, chooser) = start(&dir, &display, on_unknown.clone(), false).await;
            let look = daemon.look().await;
            assert!(look.is_err(), "{look:?}");
            assert_eq!(chooser.asked(), 0, "{on_unknown:?}");
        });
    }
}

#[test]
fn while_paused_the_chooser_waits_for_resume() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, true).await;
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 0);

        daemon.pause.resume().unwrap();
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 1);
        assert!(display.applied().is_empty());
    });
}

#[test]
fn a_setup_that_got_a_profile_or_went_away_while_paused_gets_no_chooser_at_resume() {
    for went_away in [false, true] {
        let dir = TempDir::new();
        save_profile(&dir, &panel_only(), small_panel());
        let display = laptop_only();
        in_virtual_time(async {
            let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, true).await;
            settle(&mut daemon).await;
            if went_away {
                display.disconnect(&dp1());
                settle(&mut daemon).await;
            } else {
                save_profile(&dir, &laptop_only(), extended());
            }
            daemon.pause.resume().unwrap();
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), 0, "went away: {went_away}");
        });
    }
}

#[test]
fn a_setup_plugged_in_during_a_trial_gets_the_chooser_after_it() {
    let dir = TempDir::new();
    save_profile(&dir, &panel_only(), small_panel());
    let display = panel_only();
    in_virtual_time(async {
        let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
        settle(&mut daemon).await;
        let params = TrialApplyParams {
            target: Target::Layout {
                layout: small_panel(),
            },
            timeout_secs: 60,
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        display.connect(monitor_1());
        daemon.quiet().await;
        assert_eq!(chooser.asked(), 0);

        daemon.applies.revert(2).await;
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 1);
    });
}

/// A pause or a trial that begins between the look and the opening.
#[test]
fn a_pause_or_a_trial_that_came_after_the_look_holds_the_chooser_back() {
    let dir = TempDir::new();
    let display = panel_only();
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        let config = config(&dir, &display, OnUnknownSetup::Chooser);
        let applies = Applies::start(config, events.clone(), pause.clone()).await;
        let chooser = Arc::new(FakeChooser::default());
        let config = MatchConfig {
            debounce: DEBOUNCE,
            lid: None,
            chooser: Some(chooser.clone()),
        };
        let mut matching = MatchLoop::new(applies.clone(), events, config);
        matching.last = Some(Fingerprint::new("a".repeat(64)));

        pause.pause(PAUSE_WAIT).await.unwrap();
        assert_eq!(matching.offer_chooser(false), Offer::Held);
        pause.resume().unwrap();
        let params = TrialApplyParams {
            target: Target::Layout {
                layout: small_panel(),
            },
            timeout_secs: 60,
            expect: None,
        };
        applies.trial_apply(1, params).await;
        assert_eq!(matching.offer_chooser(false), Offer::Trial);
        assert_eq!(chooser.asked(), 0);

        applies.revert(2).await;
        assert_eq!(matching.offer_chooser(false), Offer::Opened);
        assert_eq!(matching.offer_chooser(false), Offer::Had);
        assert_eq!(chooser.asked(), 1);
    });
}

#[test]
fn a_chooser_that_cannot_be_opened_is_tried_once_each_time_the_setup_appears() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let chooser = Arc::new(FakeChooser {
            broken: true,
            ..Default::default()
        });
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        let config = config(&dir, &display, OnUnknownSetup::Chooser);
        let mut daemon = Daemon::launch(config, pause, events, None, Some(chooser.clone())).await;
        settle(&mut daemon).await;
        bounce(&mut daemon, &display).await;
        assert_eq!(chooser.asked(), 1, "tried again for the same setup");
        replug(&mut daemon, &display, monitor_1()).await;
        // Once for the docked setup, once for the panel alone, once for the docked again.
        assert_eq!(chooser.asked(), 3);
        assert!(display.applied().is_empty());
    });
}

/// How the user gets a layout, from the chooser or elsewhere.
#[derive(Debug, Clone, Copy)]
enum Pick {
    Saved,
    Unsaved,
    ConfirmedTrial,
}

async fn pick(daemon: &Daemon, how: Pick) {
    let target = Target::Layout { layout: extended() };
    let ok = |response: crate::protocol::Response| {
        assert!(
            matches!(response, crate::protocol::Response::Ok { .. }),
            "{response:?}"
        );
    };
    match how {
        Pick::Saved | Pick::Unsaved => {
            let save = matches!(how, Pick::Saved);
            ok(daemon.applies.apply(1, ApplyParams { target, save }).await);
        }
        Pick::ConfirmedTrial => {
            let params = TrialApplyParams {
                target,
                timeout_secs: 60,
                expect: None,
            };
            ok(daemon.applies.trial_apply(1, params).await);
            ok(daemon.applies.confirm(2).await);
        }
    }
}

#[test]
fn a_layout_the_user_picked_lets_the_chooser_open_again_for_that_setup() {
    // In the chooser, which closes after it, or elsewhere, with the chooser closed before.
    let ways = [Pick::Saved, Pick::Unsaved, Pick::ConfirmedTrial];
    for (how, closed_before) in ways.into_iter().flat_map(|how| [(how, false), (how, true)]) {
        let dir = TempDir::new();
        let display = laptop_only();
        in_virtual_time(async {
            let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), 1);
            if closed_before {
                chooser.close();
                settle(&mut daemon).await;
            }
            pick(&daemon, how).await;
            if !closed_before {
                chooser.close();
            }
            settle(&mut daemon).await;

            // The panel alone has its own; then the dock again, where a saved profile
            // fails to apply, or there is none.
            display.disconnect(&dp1());
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), 2);
            if matches!(how, Pick::Saved | Pick::ConfirmedTrial) {
                display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
            }
            display.connect(monitor_1());
            settle(&mut daemon).await;
            assert_eq!(
                chooser.asked(),
                3,
                "{how:?}, closed before: {closed_before}"
            );
        });
    }
}

/// A loop that is not run, after its first look.
async fn looked(dir: &TempDir, display: &FakeDisplay) -> (MatchLoop, Applies, Arc<FakeChooser>) {
    let events = Events::default();
    let pause = PauseState::in_memory(events.clone());
    let config = config(dir, display, OnUnknownSetup::Chooser);
    let applies = Applies::start(config, events.clone(), pause).await;
    let chooser = Arc::new(FakeChooser::default());
    let config = MatchConfig {
        debounce: DEBOUNCE,
        lid: None,
        chooser: Some(chooser.clone()),
    };
    let mut matching = MatchLoop::new(applies.clone(), events, config);
    matching.look(Due::Always).await;
    (matching, applies, chooser)
}

async fn begin_trial(applies: &Applies) {
    let params = TrialApplyParams {
        target: Target::Layout {
            layout: small_panel(),
        },
        timeout_secs: 60,
        expect: None,
    };
    applies.trial_apply(1, params).await;
}

/// A trial that starts between a look and the opening does not lose the chooser.
#[test]
fn a_trial_that_came_first_only_postpones_the_chooser() {
    // For a setup whose profile failed, and for an unknown one.
    for failed in [true, false] {
        let dir = TempDir::new();
        if failed {
            save_profile(&dir, &panel_only(), small_panel());
        }
        let display = panel_only();
        in_virtual_time(async {
            let (mut matching, applies, chooser) = looked(&dir, &display).await;
            matching.shown = None;
            let before = chooser.asked();
            begin_trial(&applies).await;
            assert_eq!(matching.offer_chooser(failed), Offer::Trial);
            matching.offer_held().await;
            assert_eq!(chooser.asked(), before);
            applies.revert(2).await;
            matching.offer_held().await;
            assert_eq!(chooser.asked(), before + 1, "failed: {failed}");
        });
    }
}

#[test]
fn a_layout_the_user_gave_the_setup_meanwhile_cancels_the_held_chooser() {
    let dir = TempDir::new();
    let display = panel_only();
    in_virtual_time(async {
        let (mut matching, applies, chooser) = looked(&dir, &display).await;
        matching.shown = None;
        let before = chooser.asked();
        begin_trial(&applies).await;
        assert_eq!(matching.offer_chooser(true), Offer::Trial);
        applies.confirm(2).await;
        matching.forget_laid_out();
        matching.offer_held().await;
        assert_eq!(chooser.asked(), before);
    });
}

/// No look is made during a trial, so the one after it finds the setup of before. That this
/// one was gone in between, with its chooser closed then, is noticed all the same.
#[test]
fn a_chooser_closed_while_another_setup_was_on_screen_during_a_trial_was_not_answered() {
    // Closed once that change had settled, before it had, or not at all.
    for closed in [Some(QUIET), Some(DEBOUNCE / 2), None] {
        let dir = TempDir::new();
        let display = laptop_only();
        in_virtual_time(async {
            let (mut daemon, chooser) = docked(&dir, &display).await;
            begin_trial(&daemon.applies).await;
            tokio::time::sleep(DEBOUNCE * 3).await;
            display.disconnect(&dp1());
            if let Some(after) = closed {
                tokio::time::sleep(after).await;
                chooser.close();
            }
            tokio::time::sleep(DEBOUNCE * 3).await;
            display.connect(monitor_1());
            tokio::time::sleep(DEBOUNCE * 3).await;
            assert_eq!(chooser.asked(), 1, "opened during the trial");
            daemon.applies.revert(2).await;
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), 2, "closed: {closed:?}");

            // This one is answered.
            chooser.close();
            settle(&mut daemon).await;
            replug(&mut daemon, &display, monitor_1()).await;
            assert_eq!(chooser.asked(), 2, "closed: {closed:?}");
        });
    }
}

/// The same with the lid, which leads to a look only at another setup.
#[test]
fn a_chooser_closed_with_the_lid_moved_during_a_trial_was_not_answered() {
    let dir = TempDir::new();
    let display = laptop_only();
    let mut config = config(&dir, &display, OnUnknownSetup::Chooser);
    let (mut lid, changes) = super::lid::Lid::open(&mut config);
    in_virtual_time(async {
        let chooser = Arc::new(FakeChooser::default());
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        let opener = Some(chooser.clone() as Arc<dyn OpenChooser>);
        let mut daemon = Daemon::launch(config, pause, events, Some(changes), opener).await;
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 1);
        begin_trial(&daemon.applies).await;
        tokio::time::sleep(DEBOUNCE * 3).await;
        lid.set(LidReading::Lid(LidState::Closed));
        tokio::time::sleep(DEBOUNCE * 3).await;
        chooser.close();
        lid.set(LidReading::Lid(LidState::Open));
        tokio::time::sleep(DEBOUNCE * 3).await;
        assert_eq!(chooser.asked(), 1);
        daemon.applies.revert(2).await;
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 2);
    });
}

#[test]
fn a_chooser_closed_on_its_own_setup_during_a_trial_was_answered() {
    // Also when a change that ended where it began waits for the look after the trial.
    for bounced in [false, true] {
        let dir = TempDir::new();
        let display = laptop_only();
        in_virtual_time(async {
            let (mut daemon, chooser) = docked(&dir, &display).await;
            begin_trial(&daemon.applies).await;
            tokio::time::sleep(DEBOUNCE * 3).await;
            if bounced {
                display.disconnect(&dp1());
                tokio::time::sleep(DEBOUNCE / 5).await;
                display.connect(monitor_1());
                tokio::time::sleep(DEBOUNCE * 3).await;
            }
            chooser.close();
            tokio::time::sleep(DEBOUNCE * 3).await;
            // Gone only after the answer, and back before the trial ends.
            display.disconnect(&dp1());
            tokio::time::sleep(DEBOUNCE * 3).await;
            display.connect(monitor_1());
            tokio::time::sleep(DEBOUNCE * 3).await;
            daemon.applies.revert(2).await;
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), 1, "bounced: {bounced}");
        });
    }
}

#[test]
fn a_setup_that_cannot_be_read_during_a_trial_makes_no_answer_and_no_second_chooser() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (mut matching, applies, chooser) = looked(&dir, &display).await;
        begin_trial(&applies).await;
        chooser.close();
        matching.chooser_ended(true, false);
        display.drop_connection();
        matching.chooser_while_look_waits().await;
        // The setup can be read again, and is the same: too late to tell.
        assert!(applies.subscribe().await.is_err(), "notices the loss");
        assert!(applies.reconnect().await);
        matching.chooser_while_look_waits().await;
        assert!(matching.dismissed.is_empty());
        assert_eq!(matching.offer_chooser(false), Offer::Had);
        assert_eq!(chooser.asked(), 1);
    });
}

/// With a change of the display and the end of the chooser both waiting, the change counts
/// first: the setup may have been gone when the user closed the chooser.
#[test]
fn a_change_that_waits_with_the_end_of_the_chooser_is_taken_first() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (mut matching, _applies, chooser) = looked(&dir, &display).await;
        let (sender, changes) = mpsc::unbounded_channel();
        sender.send(Ok(BackendEvent::Disconnected(dp1()))).unwrap();
        chooser.close();
        let watch = tokio::time::timeout(
            QUIET,
            matching.watch(Changes::Forwarded(Forwarded::from_items(changes))),
        );
        // The first look still finds the dock, the one after the change does not.
        let unplug = async {
            tokio::time::sleep(DEBOUNCE / 2).await;
            display.disconnect(&dp1());
        };
        let (ended, ()) = tokio::join!(watch, unplug);
        assert!(ended.is_err(), "the loop ended");
        assert_eq!(chooser.asked(), 2, "the panel alone gets its own");
        assert!(matching.dismissed.is_empty());
    });
}
