//! An undock into a setup the daemon has not seen (issue #218): the monitor of the dock is
//! unplugged, and X11 keeps its output enabled, on its CRTC, though it is disconnected.
//! Whatever the setup gets, such an output must not stay on (SPEC §7 case 12).

use crabrandr_core::{config::OnUnknownSetup, preset::Preset, store::ProfileStore};

use super::{
    chooser::{FakeChooser, settle, start},
    *,
};

fn dp1() -> ConnectorName {
    ConnectorName::new("DP-1")
}

/// Whether `connector` is enabled, connected or not.
fn enabled_at(display: &FakeDisplay, connector: &str) -> bool {
    display
        .backend()
        .query()
        .unwrap()
        .iter()
        .any(|o| o.connector.as_str() == connector && o.current.is_enabled())
}

fn profile_count(dir: &TempDir) -> usize {
    ProfileStore::new(dir.path().join("config"))
        .profiles()
        .list()
        .unwrap()
        .items
        .len()
}

/// The monitor right of the panel, then gone: the panel alone, at 0,0 and primary.
fn panel_left_of_the_monitor() -> Layout {
    extended()
}

/// The monitor left of the panel, then gone: the panel moves to 0,0.
fn panel_right_of_the_monitor() -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, enabled(1920, false)),
            (external_monitor(), enabled(0, true)),
        ]
        .into(),
    }
}

/// The monitor alone, the panel off: the dark-screen rescue lights the panel.
fn monitor_alone() -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, OutputConfig::Disabled),
            (external_monitor(), enabled(0, true)),
        ]
        .into(),
    }
}

/// Docked with the profile of the dock on screen, then the monitor unplugged.
async fn undocked(
    dir: &TempDir,
    display: &FakeDisplay,
    on_unknown: OnUnknownSetup,
    docked: &str,
) -> (Daemon, Arc<FakeChooser>) {
    let (mut daemon, chooser) = start(dir, display, on_unknown, false).await;
    daemon.applied(docked).await;
    settle(&mut daemon).await;
    assert_eq!(chooser.asked(), 0, "the docked setup has its profile");
    display.disconnect(&dp1());
    (daemon, chooser)
}

#[test]
fn an_undock_into_an_unknown_setup_switches_the_gone_output_off() {
    for docked in [
        panel_left_of_the_monitor(),
        panel_right_of_the_monitor(),
        monitor_alone(),
    ] {
        let dir = TempDir::new();
        let display = laptop_only();
        let name = save_profile(&dir, &laptop_only(), docked.clone());
        in_virtual_time(async {
            let (mut daemon, chooser) =
                undocked(&dir, &display, OnUnknownSetup::Chooser, &name).await;
            let look = daemon.look().await;
            assert!(matches!(look, Ok(Matched::Unknown { .. })), "{look:?}");
            settle(&mut daemon).await;

            // The panel alone, at its mode, at 0,0 and primary; the output that is gone is
            // off, so the window manager moves its workspaces away.
            assert!(!enabled_at(&display, "DP-1"), "{docked:?}");
            assert!(shows(&display, &full_panel_resolved()), "{docked:?}");
            // The user is offered to keep it, and nothing was saved for them.
            assert_eq!(chooser.asked(), 1);
            assert_eq!(profile_count(&dir), 1);
        });
    }
}

#[test]
fn with_nothing_for_an_unknown_setup_the_gone_output_is_switched_off_too() {
    let dir = TempDir::new();
    let display = laptop_only();
    let name = save_profile(&dir, &laptop_only(), extended());
    in_virtual_time(async {
        let (mut daemon, chooser) = undocked(&dir, &display, OnUnknownSetup::Nothing, &name).await;
        daemon.no_apply().await;
        assert!(shows(&display, &full_panel_resolved()));
        assert_eq!(chooser.asked(), 0);
        assert_eq!(profile_count(&dir), 1);
    });
}

#[test]
fn while_paused_the_gone_output_stays_on_until_resume_switches_it_off() {
    let dir = TempDir::new();
    let display = laptop_only();
    let name = save_profile(&dir, &laptop_only(), panel_right_of_the_monitor());
    in_virtual_time(async {
        let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
        daemon.applied(&name).await;
        settle(&mut daemon).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        let applies = display.applied().len();

        display.disconnect(&dp1());
        daemon.no_apply().await;
        // Paused: nothing changes on screen (R-DMN-5).
        assert!(enabled_at(&display, "DP-1"));
        assert_eq!(display.applied().len(), applies);
        assert_eq!(chooser.asked(), 0, "no chooser while paused");

        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        // The output that is gone is off; the panel keeps what it showed, at 0,0.
        assert!(!enabled_at(&display, "DP-1"));
        assert!(shows(&display, &full_panel_resolved()));
        assert_eq!(display.applied().len(), applies + 1);
        assert_eq!(chooser.asked(), 1, "the chooser on resume");
        assert_eq!(profile_count(&dir), 1);
    });
}

#[test]
fn an_undock_while_paused_resumed_within_one_debounce_switches_the_gone_output_off() {
    let dir = TempDir::new();
    let display = laptop_only();
    let name = save_profile(&dir, &laptop_only(), extended());
    in_virtual_time(async {
        let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
        daemon.applied(&name).await;
        settle(&mut daemon).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();

        display.disconnect(&dp1());
        tokio::time::sleep(DEBOUNCE / 2).await;
        daemon.pause.resume().unwrap();
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::Unknown { .. })), "{look:?}");
        settle(&mut daemon).await;
        assert!(!enabled_at(&display, "DP-1"));
        assert!(shows(&display, &full_panel_resolved()));
        assert_eq!(chooser.asked(), 1);
    });
}

#[test]
fn a_gone_output_held_back_by_the_pause_is_left_alone_after_another_change() {
    let dir = TempDir::new();
    let display = laptop_only();
    let name = save_profile(&dir, &laptop_only(), extended());
    in_virtual_time(async {
        let (mut daemon, _chooser) = start(&dir, &display, OnUnknownSetup::Nothing, false).await;
        daemon.applied(&name).await;
        settle(&mut daemon).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        let applies = display.applied().len();

        display.disconnect(&dp1());
        daemon.no_apply().await;
        // The monitor back while paused: the setup the user paused on, which they keep.
        display.connect(monitor_1());
        daemon.no_apply().await;
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied().len(), applies);
    });
}

#[test]
fn two_monitors_gone_one_after_the_other_leave_the_panel_alone() {
    let dir = TempDir::new();
    let display = with_both();
    let name = save_profile(&dir, &with_both(), three());
    in_virtual_time(async {
        let (mut daemon, chooser) = start(&dir, &display, OnUnknownSetup::Chooser, false).await;
        daemon.applied(&name).await;
        settle(&mut daemon).await;

        display.disconnect(&dp1());
        tokio::time::sleep(DEBOUNCE / 2).await;
        display.disconnect(&ConnectorName::new("DP-2"));
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::Unknown { .. })), "{look:?}");
        settle(&mut daemon).await;
        assert!(shows(&display, &full_panel_resolved()));
        assert_eq!(chooser.asked(), 1);
    });
}

#[test]
fn an_undock_into_a_known_setup_applies_its_profile_without_the_gone_output() {
    let dir = TempDir::new();
    let display = laptop_only();
    let alone = save_profile(&dir, &panel_only(), small_panel());
    let name = save_profile(&dir, &laptop_only(), extended());
    in_virtual_time(async {
        let (mut daemon, chooser) = undocked(&dir, &display, OnUnknownSetup::Chooser, &name).await;
        daemon.applied(&alone).await;
        settle(&mut daemon).await;
        assert!(shows(&display, &small_panel_resolved()));
        assert_eq!(chooser.asked(), 0);
    });
}

#[test]
fn switching_off_a_gone_output_that_fails_is_not_tried_again_on_the_same_setup() {
    let dir = TempDir::new();
    let display = laptop_only();
    let name = save_profile(&dir, &laptop_only(), extended());
    in_virtual_time(async {
        let (mut daemon, _chooser) = start(&dir, &display, OnUnknownSetup::Nothing, false).await;
        daemon.applied(&name).await;
        settle(&mut daemon).await;
        let applies = display.applied().len();

        // After `DP-1` is off, so the rollback reports a change.
        display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
        display.disconnect(&dp1());
        daemon.no_apply().await;
        // Tried once, rolled back; the changes the rollback reports lead to no other try.
        assert!(enabled_at(&display, "DP-1"));
        assert_eq!(display.applied().len(), applies);

        // The next setup change tries again.
        display.connect(monitor_1());
        daemon.applied(&name).await;
        settle(&mut daemon).await;
        display.disconnect(&dp1());
        daemon.no_apply().await;
        assert!(shows(&display, &full_panel_resolved()));
    });
}

/// Docked with a small panel mode, which no preset would give: whether a preset or only the
/// switch-off ran shows in the panel's mode.
fn small_panel_and_monitor() -> Layout {
    let mut layout = small_panel();
    layout
        .outputs
        .insert(external_monitor(), enabled(1280, false));
    layout
}

/// Paused and undocked from [`small_panel_and_monitor`] into a setup that gets the preset
/// `internal only`: the look is refused, so `resume` owes it.
async fn undocked_while_paused_with_a_preset(dir: &TempDir, display: &FakeDisplay) -> Daemon {
    let name = save_profile(dir, &laptop_only(), small_panel_and_monitor());
    let preset = OnUnknownSetup::Preset(Preset::InternalOnly);
    let (mut daemon, _chooser) = start(dir, display, preset, false).await;
    daemon.applied(&name).await;
    settle(&mut daemon).await;
    daemon.pause.pause(PAUSE_WAIT).await.unwrap();
    display.disconnect(&dp1());
    daemon.no_apply().await;
    assert!(enabled_at(display, "DP-1"));
    daemon
}

#[test]
fn the_look_a_resume_owes_switches_the_gone_output_off_with_its_preset() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = undocked_while_paused_with_a_preset(&dir, &display).await;
        let applies = display.applied().len();

        daemon.pause.resume().unwrap();
        settle(&mut daemon).await;
        assert!(!enabled_at(&display, "DP-1"));
        assert!(shows(&display, &full_panel_resolved()));
        // The preset alone: no switch-off of its own went before it.
        assert_eq!(display.applied().len(), applies + 1);
    });
}

#[test]
fn a_preset_that_fails_on_resume_still_leaves_the_gone_output_off() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = undocked_while_paused_with_a_preset(&dir, &display).await;
        let applies = display.applied().len();

        display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
        daemon.pause.resume().unwrap();
        settle(&mut daemon).await;
        assert!(!enabled_at(&display, "DP-1"));
        // The panel keeps its mode: the preset failed, the switch-off did not.
        assert!(shows(&display, &small_panel_resolved()));
        assert_eq!(display.applied().len(), applies + 1);
    });
}

/// The panel as the user sets it by hand while paused, the gone output left on.
fn set_panel_by_hand(display: &FakeDisplay) {
    display.set_by_hand(&ConnectorName::new("eDP-1"), small_panel_at(1920));
}

fn small_panel_at(x: i32) -> OutputConfig {
    let OutputConfig::Enabled(mut settings) = small_panel().outputs[&MonitorId::Internal] else {
        unreachable!()
    };
    settings.position.x = x;
    OutputConfig::Enabled(settings)
}

#[test]
fn a_layout_set_by_hand_while_paused_is_left_alone_on_resume() {
    // Looked at before the resume, or still settling when it comes.
    for looked in [true, false] {
        let dir = TempDir::new();
        let display = laptop_only();
        let name = save_profile(&dir, &laptop_only(), extended());
        in_virtual_time(async {
            let (mut daemon, _chooser) =
                start(&dir, &display, OnUnknownSetup::Nothing, false).await;
            daemon.applied(&name).await;
            settle(&mut daemon).await;
            daemon.pause.pause(PAUSE_WAIT).await.unwrap();
            display.disconnect(&dp1());
            daemon.no_apply().await;
            let applies = display.applied().len();

            set_panel_by_hand(&display);
            if looked {
                daemon.no_apply().await;
            } else {
                tokio::time::sleep(DEBOUNCE / 4).await;
            }
            daemon.pause.resume().unwrap();
            daemon.no_apply().await;
            assert_eq!(display.applied().len(), applies, "looked: {looked}");
            assert!(enabled_at(&display, "DP-1"), "looked: {looked}");
        });
    }
}

#[test]
fn a_primary_changed_by_hand_while_paused_keeps_the_gone_output_on_resume() {
    // Changed for good, or changed back after a look has seen it.
    for back in [false, true] {
        let dir = TempDir::new();
        let display = laptop_only();
        let name = save_profile(&dir, &laptop_only(), extended());
        in_virtual_time(async {
            let (mut daemon, _chooser) =
                start(&dir, &display, OnUnknownSetup::Nothing, false).await;
            daemon.applied(&name).await;
            settle(&mut daemon).await;
            daemon.pause.pause(PAUSE_WAIT).await.unwrap();
            display.disconnect(&dp1());
            daemon.no_apply().await;
            let applies = display.applied().len();

            let panel = ConnectorName::new("eDP-1");
            let outputs = display.backend().query().unwrap();
            let before = outputs
                .iter()
                .find(|o| o.connector == panel)
                .unwrap()
                .current;
            let OutputConfig::Enabled(mut settings) = before else {
                panic!("the panel is lit")
            };
            settings.primary = !settings.primary;
            display.set_by_hand(&panel, OutputConfig::Enabled(settings));
            daemon.no_apply().await;
            if back {
                display.set_by_hand(&panel, before);
                daemon.no_apply().await;
            }

            daemon.pause.resume().unwrap();
            daemon.no_apply().await;
            assert_eq!(display.applied().len(), applies, "back: {back}");
            assert!(enabled_at(&display, "DP-1"), "back: {back}");
        });
    }
}

#[test]
fn a_look_at_another_setup_while_paused_notes_it_with_the_layout_made_by_hand() {
    let dir = TempDir::new();
    let display = with_both();
    let name = save_profile(&dir, &with_both(), three());
    in_virtual_time(async {
        let (mut daemon, _chooser) = start(&dir, &display, OnUnknownSetup::Nothing, false).await;
        daemon.applied(&name).await;
        settle(&mut daemon).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.disconnect(&dp1());
        daemon.no_apply().await;
        set_panel_by_hand(&display);
        daemon.no_apply().await;
        display.disconnect(&ConnectorName::new("DP-2"));
        daemon.no_apply().await;

        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert!(!enabled_at(&display, "DP-1"));
        assert!(!enabled_at(&display, "DP-2"));
        // The mode set by hand stays; the panel moves from x = 1920 to 0,0.
        assert!(shows(&display, &small_panel_resolved()));
    });
}

#[test]
fn a_look_that_finds_the_screen_unchanged_while_paused_keeps_the_switch_off() {
    let dir = TempDir::new();
    let display = laptop_only();
    let name = save_profile(&dir, &laptop_only(), extended());
    in_virtual_time(async {
        let (mut daemon, _chooser) = start(&dir, &display, OnUnknownSetup::Nothing, false).await;
        daemon.applied(&name).await;
        settle(&mut daemon).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.disconnect(&dp1());
        daemon.no_apply().await;

        // An event that changes nothing on screen.
        let panel = ConnectorName::new("eDP-1");
        let shown = display.backend().query().unwrap();
        let current = shown.iter().find(|o| o.connector == panel).unwrap().current;
        display.set_by_hand(&panel, current);
        daemon.no_apply().await;

        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert!(!enabled_at(&display, "DP-1"));
    });
}

#[test]
fn a_switch_off_noted_for_another_setup_is_not_made_at_resume() {
    let dir = TempDir::new();
    let display = with_both();
    let name = save_profile(&dir, &with_both(), three());
    in_virtual_time(async {
        let (mut daemon, _chooser) = start(&dir, &display, OnUnknownSetup::Nothing, false).await;
        daemon.applied(&name).await;
        settle(&mut daemon).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.disconnect(&dp1());
        daemon.no_apply().await;
        let applies = display.applied().len();

        // Another monitor goes, and `resume` comes before that change settled: the setup
        // noted is not the one there now, which gets its own look.
        display.disconnect(&ConnectorName::new("DP-2"));
        tokio::time::sleep(DEBOUNCE / 4).await;
        daemon.pause.resume().unwrap();
        tokio::time::sleep(DEBOUNCE / 4).await;
        assert_eq!(display.applied().len(), applies);
        settle(&mut daemon).await;
        assert!(shows(&display, &full_panel_resolved()));
    });
}
