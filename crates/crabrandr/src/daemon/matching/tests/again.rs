//! An apply the display could not carry out, as through a dock that is not ready, is tried
//! again (R-DMN-1): when, how often, what stops it, and who hears of it when.

use std::{io, sync::mpsc::Receiver};

use crabrandr_core::{config::OnUnknownSetup, preset::Preset, store::ProfileStore};
use tracing::dispatcher::DefaultGuard;

use super::{
    chooser::{FakeChooser, settle},
    *,
};
use crate::daemon::notify::{Notice, Notices};

const ALWAYS: usize = usize::MAX;

/// A docked laptop with profiles for [`small_panel`] alone and [`extended`], hooks, and
/// everybody who hears of a failure.
struct Scene {
    display: FakeDisplay,
    daemon: Daemon,
    chooser: Arc<FakeChooser>,
    notices: Receiver<Notice>,
    hooks: HookRecorder,
    profiles: Profiles,
    dir: TempDir,
}

/// Says that the first hook runs, and holds it until told to go on.
struct HeldHook {
    began: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    wait: Mutex<Receiver<()>>,
}

impl ProcessRunner for HeldHook {
    fn run(&self, _spec: &CommandSpec, _timeout: Duration) -> io::Result<ProcessResult> {
        if let Some(began) = self.began.lock().unwrap().take() {
            began.send(()).unwrap();
            self.wait.lock().unwrap().recv_timeout(HANG_GUARD).unwrap();
        }
        Ok(exited())
    }
}

/// The step a dock fails at: lighting its monitor.
fn dock() -> Step {
    Step::on(ConnectorName::new("DP-1"), ApplyStep::Configure)
}

impl Scene {
    /// The daemon started on a dock that fails the first `failures` applies.
    async fn start(failures: usize) -> Self {
        Self::start_with(OnUnknownSetup::Chooser, laptop_only(), failures).await
    }

    async fn start_with(on_unknown: OnUnknownSetup, display: FakeDisplay, failures: usize) -> Self {
        Self::start_hooked(on_unknown, display, failures, None).await
    }

    async fn start_hooked(
        on_unknown: OnUnknownSetup,
        display: FakeDisplay,
        failures: usize,
        runner: Option<HeldHook>,
    ) -> Self {
        let dir = TempDir::new();
        let profiles = save_profiles(&dir);
        display.not_ready_at(dock(), failures);
        let (told, notices) = Notices::queued();
        let hooks = HookRecorder::default();
        let mut config = display_config(dir.path(), &display);
        config.settings.on_unknown_setup = on_unknown;
        config.hooks.pre_apply = vec!["pre".to_owned()];
        config.hooks.post_apply = vec!["post".to_owned()];
        config.runner = match runner {
            Some(held) => Box::new(held),
            None => Box::new(hooks.clone()),
        };
        config.notices = told;
        let chooser = Arc::new(FakeChooser::default());
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        let daemon = Daemon::launch(config, pause, events, None, Some(chooser.clone())).await;
        Self {
            display,
            daemon,
            chooser,
            notices,
            hooks,
            profiles,
            dir,
        }
    }

    /// Waits for the first try, which must fail.
    async fn first_failure(&mut self) {
        let look = self.daemon.look().await;
        assert!(look.is_err(), "{look:?}");
        assert_eq!(self.display.failed_applies(), 1);
        assert!(shows(&self.display, &laptop_resolved()));
        self.nothing_told();
    }

    /// The names of the events so far, without those of the setup.
    fn heard(&mut self) -> Vec<String> {
        self.daemon
            .events()
            .into_iter()
            .map(|event| event["event"].as_str().unwrap().to_owned())
            .filter(|name| name != "setup_changed")
            .collect()
    }

    /// Nobody has heard of a failure.
    fn nothing_told(&mut self) {
        assert_eq!(self.heard(), [] as [&str; 0]);
        self.no_failure_told();
    }

    fn no_failure_told(&self) {
        assert_eq!(self.notices.try_recv().ok(), None);
        assert_eq!(self.chooser.asked(), 0);
    }

    fn hook_calls(&self) -> Vec<String> {
        self.hooks
            .calls()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// The profiles are as they were saved.
    fn profiles_unchanged(&self) {
        let store = ProfileStore::new(self.dir.path().join("config"));
        let listing = store.profiles().list().unwrap();
        assert_eq!(listing.items.len(), 3);
        let docked = store.profiles().load(&self.profiles.docked).unwrap();
        assert_eq!(docked.value.layout, extended());
    }
}

fn laptop_resolved() -> ResolvedLayout {
    crate::testutil::laptop_resolved()
}

#[test]
fn a_dock_that_is_ready_at_the_third_try_gets_its_profile_as_one_apply() {
    in_virtual_time(async {
        let mut scene = Scene::start(2).await;
        scene.first_failure().await;
        let failed = Instant::now();
        // X11 reports the changes of the try and its rollback, though all is as before. They
        // lead to a look, which stops nothing.
        let dp1 = ConnectorName::new("DP-1");
        scene.display.set_by_hand(&dp1, OutputConfig::Disabled);
        let look = scene.daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        while scene.display.applied().is_empty() {
            scene.no_failure_told();
            scene.daemon.look().await.ok();
        }
        // After 1 s, then 3 s.
        assert_eq!(failed.elapsed().as_secs(), 4);
        settle(&mut scene.daemon).await;

        assert!(shows(&scene.display, &extended_resolved()));
        assert_eq!(scene.display.failed_applies(), 2);
        assert_eq!(scene.display.applied().len(), 1);
        assert_eq!(scene.hook_calls(), ["pre", "post"]);
        assert_eq!(scene.heard(), ["applied"]);
        scene.no_failure_told();
        scene.profiles_unchanged();
        assert!(scene.daemon.externals.try_recv().is_err());
    });
}

#[test]
fn a_dock_that_always_fails_is_tried_four_times_and_told_after_the_last() {
    in_virtual_time(async {
        let mut scene = Scene::start(ALWAYS).await;
        scene.first_failure().await;
        for (tries, wait) in (2..).zip(RETRY_WAITS) {
            scene.nothing_told();
            let since = Instant::now();
            while scene.display.failed_applies() < tries {
                scene.daemon.look().await.ok();
            }
            let waited = since.elapsed();
            assert!(waited >= wait, "try {tries} after {waited:?}");
            assert!(waited < wait + DEBOUNCE, "try {tries} after {waited:?}");
        }
        assert_eq!(scene.heard(), ["apply_failed"]);
        let notice = scene.notices.try_recv().expect("the failure is told");
        assert_eq!(
            notice.summary,
            format!("Profile `{}` was not applied", scene.profiles.docked)
        );
        assert_eq!(scene.chooser.asked(), 1);

        // That was the last one.
        tokio::time::sleep(QUIET * 6).await;
        assert_eq!(scene.display.failed_applies(), 1 + RETRY_WAITS.len());
        assert_eq!(scene.hook_calls(), ["pre"]);
        assert_eq!(scene.heard(), [] as [&str; 0]);
        assert_eq!(scene.chooser.asked(), 1);
        assert!(shows(&scene.display, &laptop_resolved()));
        scene.profiles_unchanged();
    });
}

#[test]
fn other_failures_are_told_at_once_and_not_tried_again() {
    for rollback_fails in [false, true] {
        in_virtual_time(async {
            let mut scene = Scene::start(0).await;
            scene.daemon.applied(&scene.profiles.docked.clone()).await;
            settle(&mut scene.daemon).await;
            // The monitor goes and comes back on a display that refuses its layout.
            scene.display.disconnect(&ConnectorName::new("DP-1"));
            settle(&mut scene.daemon).await;
            scene.heard();
            if rollback_fails {
                scene.display.not_ready_at(dock(), 1);
                scene.display.fail_rollback("stuck");
            } else {
                scene.display.fail_apply_at(dock(), "bad value");
            }
            scene.display.connect(monitor_1());
            let look = scene.daemon.look().await;
            assert!(look.is_err(), "{look:?}");
            assert_eq!(scene.heard(), ["apply_failed"]);
            assert!(scene.notices.try_recv().is_ok());
            assert_eq!(scene.chooser.asked(), 1);
            let applied = scene.display.applied().len();
            tokio::time::sleep(QUIET * 3).await;
            assert_eq!(scene.display.applied().len(), applied);
            assert_eq!(scene.display.failed_applies(), 1);
        });
    }
}

#[test]
fn a_lost_connection_is_no_reason_to_try_again() {
    in_virtual_time(async {
        let mut scene = Scene::start(0).await;
        scene.daemon.applied(&scene.profiles.docked.clone()).await;
        settle(&mut scene.daemon).await;
        scene.display.disconnect(&ConnectorName::new("DP-1"));
        settle(&mut scene.daemon).await;
        scene.display.drop_connection_at(dock());
        scene.display.connect(monitor_1());
        let look = scene.daemon.look().await;
        assert!(look.is_err(), "{look:?}");
        // The loop connects again and looks anew, with its hooks.
        settle(&mut scene.daemon).await;
        assert!(shows(&scene.display, &extended_resolved()));
        assert_eq!(scene.display.failed_applies(), 1);
        let pre = scene
            .hook_calls()
            .iter()
            .filter(|hook| *hook == "pre")
            .count();
        assert_eq!(pre, 4, "start, undock, dock, and the look after connecting");
    });
}

#[test]
fn a_connection_lost_between_two_tries_leads_to_a_look_of_its_own() {
    in_virtual_time(async {
        let mut scene = Scene::start(1).await;
        scene.first_failure().await;
        scene.display.drop_connection();
        settle(&mut scene.daemon).await;
        assert!(shows(&scene.display, &extended_resolved()));
        assert_eq!(scene.heard(), ["applied"]);
        scene.no_failure_told();
    });
}

#[test]
fn a_changed_setup_ends_the_tries_and_gets_its_own_profile() {
    in_virtual_time(async {
        let mut scene = Scene::start(ALWAYS).await;
        scene.first_failure().await;
        scene.display.disconnect(&ConnectorName::new("DP-1"));
        settle(&mut scene.daemon).await;
        assert!(shows(&scene.display, &small_panel_resolved()));
        assert_eq!(scene.display.failed_applies(), 1);
        assert_eq!(scene.heard(), ["applied"]);
        scene.no_failure_told();
    });
}

#[test]
fn an_apply_of_the_user_ends_the_tries_and_nothing_is_told() {
    in_virtual_time(async {
        let mut scene = Scene::start(1).await;
        scene.first_failure().await;
        scene.daemon.client_apply(mirrored()).await;
        settle(&mut scene.daemon).await;
        assert!(shows(&scene.display, &mirrored_resolved()));
        assert_eq!(scene.display.applied().len(), 1);
        assert_eq!(scene.heard(), ["applied"]);
        scene.no_failure_told();
        scene.profiles_unchanged();
    });
}

#[test]
fn an_apply_of_the_user_that_waits_for_a_try_to_end_is_not_followed_by_another() {
    in_virtual_time(async {
        let (began, begun) = tokio::sync::oneshot::channel();
        let (go_on, wait) = std::sync::mpsc::channel();
        let runner = HeldHook {
            began: Mutex::new(Some(began)),
            wait: Mutex::new(wait),
        };
        let mut scene =
            Scene::start_hooked(OnUnknownSetup::Chooser, laptop_only(), 2, Some(runner)).await;
        // Asked for while the first try has the engine.
        begun.await.unwrap();
        let applies = scene.daemon.applies.clone();
        let params = ApplyParams {
            target: Target::Layout { layout: mirrored() },
            save: false,
        };
        let asked = tokio::spawn(async move { applies.apply(1, params).await });
        tokio::task::yield_now().await;
        go_on.send(()).unwrap();
        settle(&mut scene.daemon).await;
        // The client's own fails too, on the same dock. No other try follows it.
        let response = asked.await.unwrap();
        assert!(
            matches!(response, crate::protocol::Response::Err { .. }),
            "{response:?}"
        );
        assert_eq!(scene.display.failed_applies(), 2);
        assert!(scene.display.applied().is_empty());
        assert_eq!(scene.chooser.asked(), 1);
    });
}

#[test]
fn an_apply_of_the_user_that_fails_ends_the_tries_and_the_failure_is_told() {
    in_virtual_time(async {
        let mut scene = Scene::start(ALWAYS).await;
        scene.first_failure().await;
        let params = ApplyParams {
            target: Target::Layout { layout: mirrored() },
            save: false,
        };
        scene.daemon.applies.apply(1, params).await;
        settle(&mut scene.daemon).await;
        assert_eq!(scene.display.failed_applies(), 2);
        // The client's, then the daemon's.
        assert_eq!(scene.heard(), ["apply_failed", "apply_failed"]);
        assert!(scene.notices.try_recv().is_ok());
        assert_eq!(scene.chooser.asked(), 1);
    });
}

#[test]
fn a_pause_ends_the_tries_and_the_chooser_waits_for_resume() {
    in_virtual_time(async {
        let mut scene = Scene::start(1).await;
        scene.first_failure().await;
        scene.daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        // At once, not when the next try would have been due.
        tokio::time::sleep(RETRY_WAITS[0] / 2).await;
        assert_eq!(scene.heard(), ["paused", "apply_failed"]);
        settle(&mut scene.daemon).await;
        assert!(scene.display.applied().is_empty());
        assert_eq!(scene.heard(), [] as [&str; 0]);
        assert!(scene.notices.try_recv().is_ok());
        assert_eq!(scene.chooser.asked(), 0);

        scene.daemon.pause.resume().unwrap();
        settle(&mut scene.daemon).await;
        assert!(scene.display.applied().is_empty());
        assert_eq!(scene.chooser.asked(), 1);
    });
}

#[test]
fn a_pause_that_is_over_before_the_next_try_ends_the_tries_too() {
    in_virtual_time(async {
        let mut scene = Scene::start(1).await;
        scene.first_failure().await;
        scene.daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        scene.daemon.pause.resume().unwrap();
        settle(&mut scene.daemon).await;
        assert!(scene.display.applied().is_empty());
        assert_eq!(scene.chooser.asked(), 1);
    });
}

#[test]
fn a_trial_ends_the_tries() {
    for confirmed in [true, false] {
        in_virtual_time(async {
            let mut scene = Scene::start(1).await;
            scene.first_failure().await;
            let params = TrialApplyParams {
                target: Target::Layout { layout: mirrored() },
                timeout_secs: 30,
                expect: None,
            };
            scene.daemon.applies.trial_apply(1, params).await;
            settle(&mut scene.daemon).await;
            assert!(shows(&scene.display, &mirrored_resolved()));
            assert_eq!(scene.chooser.asked(), 0, "not during the trial");
            if confirmed {
                scene.daemon.applies.confirm(2).await;
            } else {
                scene.daemon.applies.revert(2).await;
            }
            settle(&mut scene.daemon).await;
            let (after, choosers) = if confirmed {
                (mirrored_resolved(), 0)
            } else {
                (laptop_resolved(), 1)
            };
            assert!(shows(&scene.display, &after));
            assert_eq!(scene.chooser.asked(), choosers);
            assert_eq!(scene.display.failed_applies(), 1);
        });
    }
}

#[test]
fn a_layout_made_by_hand_ends_the_tries_and_is_the_one_saved() {
    // Changed right after the failure, so it is seen before the next try; or, with a long
    // debounce time of the change, only by the try itself.
    for by_the_try in [false, true] {
        in_virtual_time(async {
            let mut scene = Scene::start(1).await;
            scene.first_failure().await;
            if by_the_try {
                // Right before it is due: no time to settle.
                tokio::time::sleep(RETRY_WAITS[0] - POLL / 2).await;
            }
            let panel = ConnectorName::new("eDP-1");
            let by_hand = small_panel().outputs[&MonitorId::Internal];
            scene.display.set_by_hand(&panel, by_hand);
            settle(&mut scene.daemon).await;
            assert!(shows(&scene.display, &small_panel_resolved()));
            assert!(scene.display.applied().is_empty());
            scene.nothing_told();
            assert!(
                matches!(
                    scene.daemon.externals.try_recv(),
                    Ok(External::Saved { profile, .. }) if profile == scene.profiles.docked
                ),
                "saved as any layout made by hand"
            );
        });
    }
}

#[test]
fn a_daemon_that_stops_between_two_tries_makes_no_other() {
    in_virtual_time(async {
        let mut scene = Scene::start(1).await;
        scene.first_failure().await;
        assert!(scene.daemon.applies.stop(QUIET).await);
        tokio::time::sleep(QUIET * 3).await;
        assert!(scene.display.applied().is_empty());
        assert!(shows(&scene.display, &laptop_resolved()));
    });
}

#[test]
fn a_preset_in_place_of_a_profile_is_tried_again_and_what_it_stands_in_for_told_once() {
    let mut lesser = monitor_1();
    lesser.modes = vec![mode(1280, 720)];
    lesser.preferred_mode = Some(mode(1280, 720));
    let display = FakeDisplay::new([panel(), lesser]);
    in_virtual_time(async {
        let preset = OnUnknownSetup::Preset(Preset::ExtendRight);
        let mut scene = Scene::start_with(preset, display, 2).await;
        let look = scene.daemon.look().await;
        assert!(look.is_err(), "{look:?}");
        settle(&mut scene.daemon).await;
        assert_eq!(scene.display.failed_applies(), 2);
        assert_eq!(scene.display.applied().len(), 1);
        assert_eq!(scene.heard(), ["apply_failed", "applied"]);
        assert!(scene.notices.try_recv().is_ok(), "the mode is not offered");
        assert_eq!(scene.notices.try_recv().ok(), None);
        assert_eq!(scene.hook_calls(), ["pre", "post"]);
    });
}

/// Everything logged, in memory.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn capture() -> (Self, DefaultGuard) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        (logs, crate::testutil::capture_log(subscriber))
    }

    fn count(&self, text: &str) -> usize {
        let logged = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        logged.lines().filter(|line| line.contains(text)).count()
    }
}

#[test]
fn the_log_says_which_try_failed_and_which_worked() {
    let (logs, _guard) = Logs::capture();
    in_virtual_time(async {
        let mut scene = Scene::start(2).await;
        scene.first_failure().await;
        settle(&mut scene.daemon).await;
    });
    assert_eq!(logs.count("try 1 of 4 failed; trying again in 1s"), 1);
    assert_eq!(logs.count("try 2 of 4 failed; trying again in 3s"), 1);
    assert_eq!(logs.count("step 'configure' failed on DP-1"), 2);
    assert_eq!(logs.count("try 3 of 4 worked"), 1);
}
