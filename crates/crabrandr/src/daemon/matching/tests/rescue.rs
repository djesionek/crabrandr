//! A screen left dark (SPEC §7 case 7) and a profile whose mode is gone (case 5).

use std::io;

use crabrandr_core::{backend::fake::Step, config::OnUnknownSetup, preset::Preset};

use super::*;

fn config(dir: &TempDir, display: &FakeDisplay, on_unknown: OnUnknownSetup) -> DisplayConfig {
    let mut config = display_config(dir.path(), display);
    config.settings.on_unknown_setup = on_unknown;
    config
}

/// The external monitor on `DP-1` alone, the panel off.
fn external_only() -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, OutputConfig::Disabled),
            (external_monitor(), enabled(0, true)),
        ]
        .into(),
    }
}

fn external_only_resolved(connector: &str) -> ResolvedLayout {
    ResolvedLayout {
        outputs: [(ConnectorName::new(connector), enabled(0, true))].into(),
    }
}

fn dp1() -> ConnectorName {
    ConnectorName::new("DP-1")
}

fn lit(display: &FakeDisplay) -> Vec<String> {
    display
        .backend()
        .query()
        .unwrap()
        .into_iter()
        .filter(|o| o.connection == Connection::Connected && o.current.is_enabled())
        .map(|o| o.connector.to_string())
        .collect()
}

#[test]
fn while_paused_a_known_setup_gets_one_output_and_its_profile_only_on_resume() {
    let dir = TempDir::new();
    let alone = save_profile(&dir, &panel_only(), small_panel());
    save_profile(&dir, &laptop_only(), external_only());
    let display = laptop_only();
    let hooks = HookRecorder::default();
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply_after_one().await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        daemon.events();
        let (applies, calls) = (display.applied().len(), hooks.calls().len());

        display.disconnect(&dp1());
        daemon.no_apply().await;
        // The panel at its preferred mode, not the profile's, and nothing else.
        assert!(shows(&display, &full_panel_resolved()));
        assert_eq!(display.applied().len(), applies + 1);
        assert_eq!(hooks.calls().len(), calls);
        assert_eq!(daemon.events(), [setup_changed(&daemon.setup())]);

        daemon.pause.resume().unwrap();
        daemon.applied(&alone).await;
        assert!(shows(&display, &small_panel_resolved()));
    });
}

#[test]
fn a_dark_screen_with_the_lid_closed_gets_an_external_output_while_paused() {
    let dir = TempDir::new();
    let display = with_both();
    let mut config = config(&dir, &display, OnUnknownSetup::Nothing);
    config.lid = Box::new(|| Some(LidReading::Lid(LidState::Closed)));
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply().await;
        // The start lit `DP-1`: the panel is behind the closed lid.
        assert_eq!(lit(&display), ["DP-1"]);
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.disconnect(&dp1());
        daemon.no_apply().await;
        assert!(shows(&display, &external_only_resolved("DP-2")));
    });
}

#[test]
fn a_panel_the_user_lit_behind_a_closed_lid_is_left_while_the_setup_is_the_same() {
    let dir = TempDir::new();
    let display = laptop_only();
    let mut config = config(&dir, &display, OnUnknownSetup::Nothing);
    config.lid = Box::new(|| Some(LidReading::Lid(LidState::Closed)));
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply().await;
        display.backend().apply(&full_panel_resolved()).unwrap();
        daemon.no_apply().await;
        assert_eq!(lit(&display), ["eDP-1"]);
    });
}

#[test]
fn a_profile_apply_that_fails_on_a_dark_screen_is_followed_by_the_rescue() {
    let dir = TempDir::new();
    save_profile(&dir, &panel_only(), small_panel());
    save_profile(&dir, &laptop_only(), external_only());
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.no_apply_after_one().await;
        display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
        display.disconnect(&dp1());
        let look = daemon.look().await;
        assert!(look.is_err(), "{look:?}");
        daemon.no_apply().await;
        assert!(shows(&display, &full_panel_resolved()));
    });
}

#[test]
fn a_rescue_that_fails_is_not_repeated_until_the_setup_changes() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let config = config(&dir, &display, OnUnknownSetup::Nothing);
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply().await;
        display
            .backend()
            .apply(&external_only_resolved("DP-1"))
            .unwrap();
        daemon.no_apply().await;

        let panel = ConnectorName::new("eDP-1");
        display.fail_apply_at(Step::on(panel, ApplyStep::Primary), "boom");
        display.disconnect(&dp1());
        // The rollback reports changes, which lead to looks, but not to another try.
        daemon.no_apply().await;
        assert!(lit(&display).is_empty());

        display.connect(monitor_2());
        daemon.no_apply().await;
        assert_eq!(lit(&display), ["eDP-1"]);
    });
}

#[test]
fn no_rescue_while_a_trial_runs() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let config = config(&dir, &display, OnUnknownSetup::Nothing);
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply().await;
        let params = TrialApplyParams {
            target: Target::Layout {
                layout: external_only(),
            },
            timeout_secs: 60,
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        display.disconnect(&dp1());
        daemon.quiet().await;
        assert!(lit(&display).is_empty());

        daemon.applies.revert(2).await;
        daemon.no_apply().await;
        assert_eq!(lit(&display), ["eDP-1"]);
    });
}

/// The docked profile wants the external monitor alone; unplugging it leaves the screen
/// dark and the one try to light the panel fails.
async fn failed_rescue(dir: &TempDir, display: &FakeDisplay) -> Daemon {
    let mut daemon = Daemon::start(display_config(dir.path(), display)).await;
    daemon.no_apply_after_one().await;
    let panel = ConnectorName::new("eDP-1");
    display.fail_apply_at(Step::on(panel, ApplyStep::Primary), "boom");
    display.disconnect(&dp1());
    daemon.no_apply().await;
    assert!(lit(display).is_empty());
    daemon
}

#[test]
fn a_screen_switched_off_after_the_profile_applied_again_is_rescued() {
    let dir = TempDir::new();
    let docked = save_profile(&dir, &laptop_only(), external_only());
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = failed_rescue(&dir, &display).await;
        display.connect(monitor_1());
        daemon.applied(&docked).await;
        // Before the look at what the apply changed.
        display.switch_off_all();
        daemon.no_apply().await;
        assert_eq!(lit(&display), ["eDP-1"]);
    });
}

#[test]
fn a_screen_switched_off_after_a_look_applied_on_the_same_setup_is_rescued() {
    let dir = TempDir::new();
    save_profile(&dir, &laptop_only(), external_only());
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = failed_rescue(&dir, &display).await;
        let alone = save_profile(&dir, &panel_only(), small_panel());
        // The panel reports itself again: a look, at the same setup.
        let mut off = panel();
        off.current = OutputConfig::Disabled;
        display.connect(off);
        daemon.applied(&alone).await;
        display.switch_off_all();
        daemon.no_apply().await;
        assert_eq!(lit(&display), ["eDP-1"]);
    });
}

#[test]
fn a_screen_lit_by_hand_after_a_failed_rescue_is_rescued_when_dark_again() {
    let dir = TempDir::new();
    save_profile(&dir, &laptop_only(), external_only());
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = failed_rescue(&dir, &display).await;
        display.backend().apply(&full_panel_resolved()).unwrap();
        daemon.no_apply().await;
        display.switch_off_all();
        daemon.no_apply().await;
        assert_eq!(lit(&display), ["eDP-1"]);
    });
}

#[test]
fn a_layout_lit_and_switched_off_within_one_debounce_after_a_failed_rescue_is_rescued() {
    let dir = TempDir::new();
    save_profile(&dir, &laptop_only(), external_only());
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = failed_rescue(&dir, &display).await;
        display.backend().apply(&full_panel_resolved()).unwrap();
        tokio::time::sleep(DEBOUNCE / 5).await;
        display.switch_off_all();
        daemon.no_apply().await;
        assert_eq!(lit(&display), ["eDP-1"]);
    });
}

/// A `post_apply` hook that, once armed, switches every output off, before the daemon can
/// see any change the apply made.
#[derive(Clone)]
struct SwitchOff(FakeDisplay, Arc<AtomicBool>);

impl ProcessRunner for SwitchOff {
    fn run(&self, _: &CommandSpec, _: Duration) -> io::Result<ProcessResult> {
        if self.1.load(SeqCst) {
            self.0.switch_off_all();
        }
        Ok(exited())
    }
}

#[derive(Clone, Copy)]
enum Request {
    Apply,
    ApplyThatCannotSave,
    TrialApply,
}

/// A failed rescue, then the panel lit by a request of a client and off again at once.
fn dark_again_after_a_request(request: Request) {
    let dir = TempDir::new();
    save_profile(&dir, &laptop_only(), external_only());
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    let armed = Arc::new(AtomicBool::new(false));
    config.hooks.post_apply = vec!["post".to_owned()];
    config.runner = Box::new(SwitchOff(display.clone(), armed.clone()));
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply_after_one().await;
        let panel = ConnectorName::new("eDP-1");
        display.fail_apply_at(Step::on(panel, ApplyStep::Primary), "boom");
        display.disconnect(&dp1());
        daemon.no_apply().await;
        assert!(lit(&display).is_empty());

        armed.store(true, SeqCst);
        let save = matches!(request, Request::ApplyThatCannotSave);
        if save {
            // A file where the profile directory should be makes the save fail.
            let profiles = dir.path().join("config/profiles");
            std::fs::remove_dir_all(&profiles).unwrap();
            std::fs::write(&profiles, "not a directory").unwrap();
        }
        let target = Target::Layout {
            layout: small_panel(),
        };
        if let Request::TrialApply = request {
            let params = TrialApplyParams {
                target,
                timeout_secs: 60,
                expect: None,
            };
            daemon.applies.trial_apply(1, params).await;
            daemon.applies.confirm(2).await;
        } else {
            let params = ApplyParams { target, save };
            let response = daemon.applies.apply(1, params).await;
            let response = serde_json::to_value(response).unwrap();
            assert_eq!(response.get("error").is_some(), save, "{response}");
        }
        assert!(lit(&display).is_empty(), "the hook did not run");
        daemon.no_apply().await;
        assert_eq!(lit(&display), ["eDP-1"]);
    });
}

#[test]
fn a_screen_switched_off_right_after_an_apply_of_a_client_is_rescued() {
    dark_again_after_a_request(Request::Apply);
}

#[test]
fn a_screen_switched_off_right_after_an_apply_that_cannot_save_is_rescued() {
    dark_again_after_a_request(Request::ApplyThatCannotSave);
}

#[test]
fn a_screen_switched_off_right_after_a_trial_apply_is_rescued() {
    dark_again_after_a_request(Request::TrialApply);
}

#[test]
fn a_replug_of_the_same_setup_leaves_a_panel_lit_behind_a_closed_lid() {
    let dir = TempDir::new();
    let display = laptop_only();
    let mut config = config(&dir, &display, OnUnknownSetup::Nothing);
    config.lid = Box::new(|| Some(LidReading::Lid(LidState::Closed)));
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply().await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.backend().apply(&full_panel_resolved()).unwrap();
        daemon.no_apply().await;
        display.connect(monitor_1());
        daemon.no_apply().await;
        assert_eq!(lit(&display), ["eDP-1"]);
    });
}

#[test]
fn a_look_refused_by_a_trial_lights_nothing() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let config = config(&dir, &display, OnUnknownSetup::Nothing);
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply().await;
        let params = TrialApplyParams {
            target: Target::Layout {
                layout: external_only(),
            },
            timeout_secs: 60,
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        display.disconnect(&dp1());
        // The loop makes no look during a trial; one that lost the race to it does.
        let what = Automatic::Matching {
            unchanged_from: Vec::new(),
            note_screen: true,
            pending: None,
        };
        let attempt = daemon.applies.apply_automatic(what).await;
        assert!(
            matches!(
                attempt.result,
                Err(AutoApplyError::Engine(EngineError::TrialInProgress))
            ),
            "{:?}",
            attempt.result
        );
        assert!(lit(&display).is_empty());
    });
}

// --- A profile that asks for a mode that is gone ------------------------------------------

/// The monitor on `DP-1`, offering less than the profile of the setup asks for.
fn lesser_monitor() -> Output {
    let mut monitor = monitor_1();
    monitor.modes = vec![mode(1280, 720)];
    monitor.preferred_mode = Some(mode(1280, 720));
    monitor
}

/// The docked profile saved, and a display whose monitor no longer offers its mode.
fn lesser_docked(dir: &TempDir) -> FakeDisplay {
    save_profile(dir, &laptop_only(), extended());
    FakeDisplay::new([panel(), lesser_monitor()])
}

fn assert_apply_failed(event: &Value) {
    assert_eq!(event["event"], "apply_failed", "{event}");
    assert_eq!(event["output"], "DP-1", "{event}");
    assert_eq!(event["rollback"], "not_needed", "{event}");
    let message = event["message"].as_str().unwrap();
    assert!(
        message.contains("mode 1920x1080 at 60 Hz not offered"),
        "{message}"
    );
}

#[test]
fn a_profile_with_a_mode_that_is_gone_gives_way_to_the_preset() {
    let dir = TempDir::new();
    let display = lesser_docked(&dir);
    let hooks = HookRecorder::default();
    let mut config = config(&dir, &display, OnUnknownSetup::Preset(Preset::ExtendLeft));
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(
            matches!(look, Ok(Matched::Applied { profile: None, .. })),
            "{look:?}"
        );
        daemon.no_apply().await;
        // Only the preset reached the display.
        let applied = display.applied();
        assert_eq!(applied.len(), 1, "{applied:?}");
        let external = applied[0].outputs[&dp1()].settings().unwrap().mode;
        assert_eq!(external, mode(1280, 720).into());
        // One round of hooks for the look, not one more for the preset.
        assert_eq!(hooks.calls().len(), 1);
        let events = daemon.events();
        assert_eq!(events.len(), 3, "{events:?}");
        assert_apply_failed(&events[1]);
        assert_eq!(events[2]["event"], "applied");
        assert_eq!(events[2]["profile"], Value::Null);
    });
}

#[test]
fn a_profile_with_a_mode_that_is_gone_leaves_the_screen_with_nothing_configured() {
    let dir = TempDir::new();
    let display = lesser_docked(&dir);
    let hooks = HookRecorder::default();
    let mut config = config(&dir, &display, OnUnknownSetup::Chooser);
    config.hooks.post_apply = vec!["post".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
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
        daemon.quiet().await;
        assert!(display.applied().is_empty());
        assert!(hooks.calls().is_empty());
        assert!(!dir.path().join("state").join("apply-journal.toml").exists());
        let events = daemon.events();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_apply_failed(&events[1]);
    });
}

#[test]
fn a_mode_that_is_gone_on_a_dark_screen_is_followed_by_the_rescue() {
    let dir = TempDir::new();
    save_profile(&dir, &laptop_only(), extended());
    let mut off = panel();
    off.current = OutputConfig::Disabled;
    let mut other = monitor_2();
    other.current = enabled(0, true);
    let display = FakeDisplay::new([off, lesser_monitor(), other]);
    in_virtual_time(async {
        let config = config(&dir, &display, OnUnknownSetup::Nothing);
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply().await;
        display.disconnect(&ConnectorName::new("DP-2"));
        daemon.no_apply().await;
        assert!(shows(&display, &full_panel_resolved()));
    });
}

/// A `pre_apply` hook that brings the missing mode back.
#[derive(Clone)]
struct AddMode(FakeDisplay);

impl ProcessRunner for AddMode {
    fn run(&self, _: &CommandSpec, _: Duration) -> io::Result<ProcessResult> {
        self.0.connect(monitor_1());
        Ok(exited())
    }
}

#[test]
fn a_mode_the_pre_apply_hook_adds_is_applied() {
    let dir = TempDir::new();
    let display = lesser_docked(&dir);
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(AddMode(display.clone()));
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(
            matches!(
                look,
                Ok(Matched::Applied {
                    profile: Some(_),
                    ..
                })
            ),
            "{look:?}"
        );
    });
}

#[test]
fn while_paused_a_mode_that_is_gone_is_only_told_on_resume() {
    let dir = TempDir::new();
    let display = lesser_docked(&dir);
    let config = config(&dir, &display, OnUnknownSetup::Preset(Preset::ExtendLeft));
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        pause.pause(PAUSE_WAIT).await.unwrap();
        let mut daemon = Daemon::start_with(config, pause, events).await;
        daemon.no_apply().await;
        assert!(display.applied().is_empty());
        assert_eq!(daemon.events(), [setup_changed(&daemon.setup())]);

        daemon.pause.resume().unwrap();
        let look = daemon.look().await;
        assert!(
            matches!(look, Ok(Matched::Applied { profile: None, .. })),
            "{look:?}"
        );
        let events = daemon.events();
        assert!(
            events.iter().any(|e| e["event"] == "apply_failed"),
            "{events:?}"
        );
    });
}
