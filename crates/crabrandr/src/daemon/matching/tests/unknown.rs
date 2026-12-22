//! Setups no profile matches: `on_unknown_setup` (R-DMN-2).

use std::{io, sync::OnceLock};

use crabrandr_core::{
    config::{Config, OnUnknownSetup},
    preset::{Preset, PresetError},
    store::ProfileStore,
};
use tracing::{Dispatch, subscriber::DefaultGuard};

use super::*;
use crate::engine::NoLayout;

/// [`display_config`] with `on_unknown_setup` as given.
fn config(dir: &TempDir, display: &FakeDisplay, on_unknown: OnUnknownSetup) -> DisplayConfig {
    let mut config = display_config(dir.path(), display);
    config.settings.on_unknown_setup = on_unknown;
    config
}

fn preset(preset: Preset) -> OnUnknownSetup {
    OnUnknownSetup::Preset(preset)
}

/// What `extend-left` makes of the panel and one monitor on `external`: the monitor left of
/// the panel, and primary.
fn left_of_panel(external: &str) -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (ConnectorName::new("eDP-1"), enabled(1920, false)),
            (ConnectorName::new(external), enabled(0, true)),
        ]
        .into(),
    }
}

fn profile_count(dir: &TempDir) -> usize {
    ProfileStore::new(dir.path().join("config"))
        .profiles()
        .list()
        .unwrap()
        .items
        .len()
}

fn preset_applied() -> Value {
    serde_json::to_value(crate::protocol::Event::Applied {
        by: crate::protocol::Actor::Daemon,
        profile: None,
    })
    .unwrap()
}

async fn applied_preset(daemon: &mut Daemon) {
    let look = daemon.look().await;
    assert!(
        matches!(look, Ok(Matched::Applied { profile: None, .. })),
        "{look:?}"
    );
}

/// What the loop logs on this thread, while the guard lives.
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
        // A second dispatcher that stays: with only one, a callsite first reached by a
        // test on another thread could be cached as never wanted.
        static OTHER: OnceLock<Dispatch> = OnceLock::new();
        OTHER.get_or_init(|| {
            Dispatch::new(
                tracing_subscriber::fmt()
                    .with_writer(io::sink)
                    .with_max_level(tracing::Level::TRACE)
                    .finish(),
            )
        });
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    /// The lines about a setup without a profile.
    fn unknown_lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("no profile for this setup"))
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn the_configured_value_reaches_the_engine() {
    let config = Config::parse("on_unknown_setup = \"preset:mirror\"").unwrap();
    assert_eq!(
        Settings::from_config(&config).on_unknown_setup,
        preset(Preset::Mirror)
    );
}

#[test]
fn an_unknown_setup_gets_the_preset_once_and_no_profile_is_saved() {
    let dir = TempDir::new();
    let display = laptop_only();
    let hooks = HookRecorder::default();
    let start = || {
        let mut config = config(&dir, &display, preset(Preset::ExtendLeft));
        config.hooks.pre_apply = vec!["pre".to_owned()];
        config.hooks.post_apply = vec!["post".to_owned()];
        config.runner = Box::new(hooks.clone());
        config
    };
    in_virtual_time(async {
        let mut daemon = Daemon::start(start()).await;
        applied_preset(&mut daemon).await;
        assert!(shows(&display, &left_of_panel("DP-1")));
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        daemon.quiet().await;
        assert_eq!(
            daemon.events(),
            [setup_changed(&daemon.setup()), preset_applied()]
        );
        assert_eq!(profile_count(&dir), 0);
        daemon.stop();

        // The setup is still unknown, and its preset is on screen: nothing to do (R-DMN-3).
        let mut daemon = Daemon::start(start()).await;
        let look = daemon.look().await;
        assert!(
            matches!(
                look,
                Ok(Matched::PresetShown {
                    preset: Preset::ExtendLeft
                })
            ),
            "{look:?}"
        );
        daemon.quiet().await;
        assert_eq!(display.applied(), [left_of_panel("DP-1")]);
        let calls: Vec<_> = hooks.calls().into_iter().map(|call| call.1).collect();
        assert_eq!(calls, ["pre_apply", "post_apply"]);
    });
}

#[test]
fn nothing_and_chooser_leave_the_screen_alone_and_say_so() {
    for (on_unknown, expected, said) in [
        (
            OnUnknownSetup::Nothing,
            NoLayout::Nothing,
            "nothing applied",
        ),
        (
            OnUnknownSetup::Chooser,
            NoLayout::NoChooser,
            "nothing applied (the daemon cannot open the chooser)",
        ),
    ] {
        let dir = TempDir::new();
        let display = laptop_only();
        let hooks = HookRecorder::default();
        let mut config = config(&dir, &display, on_unknown);
        config.hooks.pre_apply = vec!["pre".to_owned()];
        config.runner = Box::new(hooks.clone());
        in_virtual_time(async {
            let (logs, _guard) = Logs::capture();
            let mut daemon = Daemon::start(config).await;
            let look = daemon.look().await;
            assert!(
                matches!(&look, Ok(Matched::Unknown { fallback, .. }) if *fallback == expected),
                "{look:?}"
            );
            daemon.quiet().await;
            assert!(display.applied().is_empty());
            assert!(hooks.calls().is_empty());
            let lines = logs.unknown_lines();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].ends_with(said), "{lines:?}");
        });
    }
}

#[test]
fn a_refused_preset_applies_nothing_and_logs_one_line_per_setup() {
    let dir = TempDir::new();
    let display = panel_only();
    let hooks = HookRecorder::default();
    let mut config = config(&dir, &display, preset(Preset::ExternalOnly));
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let (logs, _guard) = Logs::capture();
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        let refused = NoLayout::PresetRefused {
            preset: Preset::ExternalOnly,
            error: PresetError::NoExternalMonitor,
        };
        assert!(
            matches!(&look, Ok(Matched::Unknown { fallback, .. }) if *fallback == refused),
            "{look:?}"
        );
        daemon.quiet().await;
        assert!(display.applied().is_empty());
        assert!(hooks.calls().is_empty());
        assert_eq!(daemon.events(), [setup_changed(&daemon.setup())]);
        let lines = logs.unknown_lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("`external-only` cannot be used: no external monitor"),
            "{lines:?}"
        );

        // A setup the preset fits gets it.
        display.connect(monitor_1());
        applied_preset(&mut daemon).await;
    });
}

#[test]
fn while_paused_the_preset_waits_for_resume() {
    let dir = TempDir::new();
    let display = laptop_only();
    let hooks = HookRecorder::default();
    let mut config = config(&dir, &display, preset(Preset::ExtendLeft));
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        pause.pause(PAUSE_WAIT).await.unwrap();
        let mut daemon = Daemon::start_with(config, pause, events).await;
        refused(&mut daemon).await;
        daemon.quiet().await;
        assert!(display.applied().is_empty());
        assert!(hooks.calls().is_empty());

        daemon.pause.resume().unwrap();
        applied_preset(&mut daemon).await;
        assert!(shows(&display, &left_of_panel("DP-1")));
    });
}

#[test]
fn a_preset_found_on_screen_while_paused_forgets_the_held_back_apply() {
    let dir = TempDir::new();
    let display = panel_only();
    in_virtual_time(async {
        let config = config(&dir, &display, preset(Preset::ExtendLeft));
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::PresetShown { .. })), "{look:?}");
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.connect(monitor_1());
        refused(&mut daemon).await;

        // The user makes the preset's layout by hand, and the monitor is replugged.
        display.backend().apply(&left_of_panel("DP-1")).unwrap();
        display.disconnect(&ConnectorName::new("DP-1"));
        display.connect(output("DP-1", Some(edid(1)), enabled(0, true)));
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::PresetShown { .. })), "{look:?}");

        // Then another layout of their own: resuming leaves it.
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert!(shows(&display, &mirrored_resolved()));
    });
}

#[test]
fn a_preset_waits_for_a_trial_to_end() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let config = config(&dir, &display, preset(Preset::ExtendLeft));
        let mut daemon = Daemon::start(config).await;
        applied_preset(&mut daemon).await;
        daemon.no_apply().await;

        let params = TrialApplyParams {
            target: Target::Layout {
                layout: small_panel(),
            },
            timeout_secs: 60,
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        assert!(daemon.applies.trial_running());
        display.connect(monitor_2());
        daemon.quiet().await;
        assert_eq!(display.applied().len(), 2, "the preset and the trial");

        daemon.applies.revert(2).await;
        applied_preset(&mut daemon).await;
        assert_eq!(display.applied().len(), 4, "plus the revert and the preset");
    });
}

#[test]
fn a_preset_is_not_applied_to_a_setup_that_changed_during_the_hooks() {
    let dir = TempDir::new();
    let display = with_both();
    let runner = UnplugOnce {
        display: display.clone(),
        done: Arc::default(),
        calls: Arc::default(),
    };
    let mut config = config(&dir, &display, preset(Preset::ExtendLeft));
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(runner);
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(
            matches!(look, Ok(Matched::SetupChangedBeforePreset { .. })),
            "{look:?}"
        );
        applied_preset(&mut daemon).await;
        // Only for what was left: the panel and `DP-2`.
        assert_eq!(display.applied().len(), 1);
        assert!(shows(&display, &left_of_panel("DP-2")));
    });
}

#[test]
fn a_failed_preset_apply_is_not_tried_again_for_the_same_setup() {
    let dir = TempDir::new();
    let display = laptop_only();
    display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
    in_virtual_time(async {
        let config = config(&dir, &display, preset(Preset::ExtendLeft));
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(look.is_err(), "{look:?}");
        // The events of the apply and its rollback lead to a look, not to another try.
        daemon.no_apply().await;
        let events = daemon.events();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1]["event"], "apply_failed");
    });
}

/// Writes a profile file that cannot be read.
fn break_a_profile(store: &std::path::Path) {
    let profiles = store.join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    std::fs::write(profiles.join("broken.toml"), "not a profile").unwrap();
}

/// Unplugs `DP-1` and plugs it in again, switched off, in two bursts.
async fn replug(daemon: &mut Daemon, display: &FakeDisplay) {
    display.disconnect(&ConnectorName::new("DP-1"));
    daemon.no_apply().await;
    display.connect(monitor_1());
    daemon.no_apply().await;
}

#[test]
fn no_preset_while_a_profile_file_cannot_be_read() {
    let dir = TempDir::new();
    break_a_profile(&dir.path().join("config"));
    // The setup may well be the broken profile's, with its layout on screen.
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();
    let hooks = HookRecorder::default();
    let mut config = config(&dir, &display, preset(Preset::ExtendLeft));
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let (logs, _guard) = Logs::capture();
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(
            matches!(
                &look,
                Ok(Matched::Unknown {
                    fallback: NoLayout::UnreadableProfiles,
                    ..
                })
            ),
            "{look:?}"
        );
        daemon.no_apply().await;
        assert_eq!(display.applied(), [extended_resolved()]);
        assert!(hooks.calls().is_empty());
        let lines = logs.unknown_lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("WARN"), "{lines:?}");
        assert!(lines[0].contains("broken.toml"), "{lines:?}");
    });
}

#[test]
fn a_profile_file_that_breaks_during_the_hooks_stops_the_preset() {
    #[derive(Clone)]
    struct Break(std::path::PathBuf);
    impl ProcessRunner for Break {
        fn run(&self, _: &CommandSpec, _: Duration) -> std::io::Result<ProcessResult> {
            break_a_profile(&self.0);
            Ok(exited())
        }
    }
    let dir = TempDir::new();
    let display = laptop_only();
    let mut config = config(&dir, &display, preset(Preset::ExtendLeft));
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(Break(dir.path().join("config")));
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(
            matches!(
                &look,
                Ok(Matched::Unknown {
                    fallback: NoLayout::UnreadableProfiles,
                    ..
                })
            ),
            "{look:?}"
        );
        assert!(display.applied().is_empty());
    });
}

#[test]
fn nothing_applied_is_said_once_per_setup() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (logs, _guard) = Logs::capture();
        let config = config(&dir, &display, OnUnknownSetup::Nothing);
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply().await;
        for _ in 0..3 {
            replug(&mut daemon, &display).await;
        }
        // One line for the panel with the monitor, one for the panel alone.
        let lines = logs.unknown_lines();
        assert_eq!(lines.len(), 2, "{lines:?}");

        // Another reason is news.
        break_a_profile(&dir.path().join("config"));
        replug(&mut daemon, &display).await;
        let lines = logs.unknown_lines();
        assert_eq!(lines.len(), 4, "{lines:?}");
    });
}

#[test]
fn a_setup_that_got_a_layout_is_said_again() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let (logs, _guard) = Logs::capture();
        let config = config(&dir, &display, OnUnknownSetup::Nothing);
        let mut daemon = Daemon::start(config).await;
        daemon.no_apply().await;
        assert_eq!(logs.unknown_lines().len(), 1);

        // The setup gets a profile, then loses it.
        let name = save_profile(&dir, &laptop_only(), extended());
        display.disconnect(&ConnectorName::new("DP-1"));
        daemon.no_apply().await;
        display.connect(monitor_1());
        daemon.applied(&name).await;
        daemon.no_apply().await;
        ProfileStore::new(dir.path().join("config"))
            .profiles()
            .delete(&name)
            .unwrap();
        replug(&mut daemon, &display).await;
        let lines = logs.unknown_lines();
        // Alone, with the monitor, and with it again after the profile.
        assert_eq!(lines.len(), 3, "{lines:?}");
    });
}

/// `external-only` on the laptop, then the monitor goes: the preset is refused for the
/// panel alone, and the panel is off.
async fn on_the_external_only(daemon: &mut Daemon, display: &FakeDisplay) {
    applied_preset(daemon).await;
    daemon.no_apply().await;
    let outputs = display.backend().query().unwrap();
    let panel = outputs.iter().find(|o| o.connector.is_internal()).unwrap();
    assert!(!panel.current.is_enabled());
}

#[test]
fn a_dark_screen_after_nothing_is_applied_gets_the_panel() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let config = config(&dir, &display, preset(Preset::ExternalOnly));
        let mut daemon = Daemon::start(config).await;
        on_the_external_only(&mut daemon, &display).await;
        display.disconnect(&ConnectorName::new("DP-1"));
        daemon.no_apply().await;
        assert!(shows(&display, &full_panel_resolved()));
        assert_eq!(display.applied().len(), 2, "the preset and the rescue");
    });
}

#[test]
fn while_paused_the_dark_screen_check_runs_all_the_same() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let config = config(&dir, &display, preset(Preset::ExternalOnly));
        let mut daemon = Daemon::start(config).await;
        on_the_external_only(&mut daemon, &display).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.disconnect(&ConnectorName::new("DP-1"));
        daemon.no_apply().await;
        assert!(shows(&display, &full_panel_resolved()));
        assert_eq!(display.applied().len(), 2, "the preset and the rescue");

        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied().len(), 2);
    });
}

/// Leaves `DP-1` offering only 1280x720 during the first `pre_apply` hook.
#[derive(Clone)]
struct NewModes {
    display: FakeDisplay,
    done: Arc<AtomicBool>,
}

impl ProcessRunner for NewModes {
    fn run(&self, _: &CommandSpec, _: Duration) -> std::io::Result<ProcessResult> {
        if !self.done.swap(true, SeqCst) {
            let mut monitor = monitor_1();
            monitor.modes = vec![mode(1280, 720)];
            monitor.preferred_mode = Some(mode(1280, 720));
            self.display.disconnect(&monitor.connector);
            self.display.connect(monitor);
        }
        Ok(exited())
    }
}

#[test]
fn the_preset_is_made_for_what_the_monitors_offer_after_the_hooks() {
    let dir = TempDir::new();
    let display = laptop_only();
    let mut config = config(&dir, &display, preset(Preset::ExtendLeft));
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(NewModes {
        display: display.clone(),
        done: Arc::default(),
    });
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        applied_preset(&mut daemon).await;
        let applied = display.applied();
        let outputs = &applied[0].outputs;
        assert!(
            matches!(
                outputs[&ConnectorName::new("DP-1")],
                OutputConfig::Enabled(settings) if settings.mode == mode(1280, 720).into()
            ),
            "{outputs:?}"
        );
    });
}
