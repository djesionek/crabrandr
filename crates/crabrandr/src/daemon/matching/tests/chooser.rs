//! When the chooser is opened (R-DMN-2, SPEC §7 case 5), with a fake in the place of the
//! process.

use crabrandr_core::{config::OnUnknownSetup, preset::Preset, store::ProfileStore};

use super::*;
use crate::{chooser::OpenChooser, engine::NoLayout};

/// Counts the choosers asked for; `broken` ones cannot be opened.
#[derive(Debug, Default)]
pub(super) struct FakeChooser {
    asked: AtomicUsize,
    broken: bool,
}

impl OpenChooser for FakeChooser {
    fn open(&self) -> Result<(), String> {
        self.asked.fetch_add(1, SeqCst);
        if self.broken {
            Err("there is no display".to_owned())
        } else {
            Ok(())
        }
    }
}

impl FakeChooser {
    pub(super) fn asked(&self) -> usize {
        self.asked.load(SeqCst)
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

        // The panel alone is another unknown setup; the docked one had its chooser.
        display.disconnect(&dp1());
        settle(&mut daemon).await;
        assert_eq!(chooser.asked(), 2);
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

        // What the chooser's pick does: a profile for this setup.
        let name = save_profile(&dir, &laptop_only(), extended());
        replug(&mut daemon, &display, monitor_1()).await;
        assert!(shows(&display, &extended_resolved()));
        let before = chooser.asked();

        ProfileStore::new(dir.path().join("config"))
            .profiles()
            .delete(&name)
            .unwrap();
        replug(&mut daemon, &display, monitor_1()).await;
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
fn a_chooser_that_cannot_be_opened_leaves_the_screen_alone_and_is_not_retried() {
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
        replug(&mut daemon, &display, monitor_1()).await;
        // Once for the docked setup, once for the panel alone.
        assert_eq!(chooser.asked(), 2);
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
    for how in [Pick::Saved, Pick::Unsaved, Pick::ConfirmedTrial] {
        let dir = TempDir::new();
        let display = laptop_only();
        in_virtual_time(async {
            let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
            settle(&mut daemon).await;
            assert_eq!(chooser.asked(), 1);
            pick(&daemon, how).await;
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
            assert_eq!(chooser.asked(), 3, "{how:?}");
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
            matching.offered.clear();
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
        matching.offered.clear();
        let before = chooser.asked();
        begin_trial(&applies).await;
        assert_eq!(matching.offer_chooser(true), Offer::Trial);
        applies.confirm(2).await;
        matching.forget_laid_out();
        matching.offer_held().await;
        assert_eq!(chooser.asked(), before);
    });
}
