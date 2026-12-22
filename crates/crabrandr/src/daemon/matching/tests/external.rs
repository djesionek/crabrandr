//! Layouts made outside the daemon (SPEC §7 case 10, R-PROF-7): saved once they stayed,
//! and nothing the daemon put on screen ever is.

use std::{collections::BTreeMap, path::Path};

use crabrandr_core::{
    model::{Profile, RequestedMode},
    store::ProfileStore,
};

use super::*;
use crate::{
    daemon::applies::{
        External,
        autosave::{Ignored, unsaveable},
    },
    engine::SaveKind,
};

/// Every file of the profile store and the choice file, with its contents.
fn store_files(dir: &TempDir) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, at: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(at) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, files);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                files.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    let root = dir.path().join("config");
    walk(&root, &root, &mut files);
    files
}

fn store(dir: &TempDir) -> ProfileStore {
    ProfileStore::new(dir.path().join("config"))
}

fn layout_of(dir: &TempDir, name: &str) -> Layout {
    store(dir).profiles().load(name).unwrap().value.layout
}

/// The fingerprint of the setup `display` shows, lid open.
fn fingerprint_of(dir: &TempDir, display: &FakeDisplay) -> Fingerprint {
    let engine = Engine::new(
        dir.path().join("config"),
        dir.path().join("scratch"),
        Settings::default(),
        Box::new(SystemClock),
    );
    engine
        .fingerprint_of(&display.backend().query().unwrap(), OPEN)
        .unwrap()
}

/// Writes a profile as it is, unchecked.
fn put_profile(dir: &TempDir, name: &str, fingerprint: &Fingerprint, layout: Layout) {
    store(dir)
        .profiles()
        .create(Profile {
            name: name.to_owned(),
            fingerprint: fingerprint.clone(),
            layout,
            hooks: Default::default(),
        })
        .unwrap();
}

fn choose(dir: &TempDir, fingerprint: &Fingerprint, name: &str) {
    std::fs::write(
        dir.path().join("config/preferred.toml"),
        format!("[setups]\n\"{fingerprint}\" = \"{name}\"\n"),
    )
    .unwrap();
}

impl Daemon {
    /// Waits for the next layout made outside the daemon that stayed.
    async fn external(&mut self) -> External {
        self.externals.recv().await.expect("the loop stopped")
    }

    /// Waits until nothing more is reported within [`QUIET`], asserting that nothing was
    /// saved.
    async fn nothing_saved(&mut self) {
        while let Ok(external) = tokio::time::timeout(QUIET, self.externals.recv()).await {
            let external = external.expect("the loop stopped");
            assert!(
                !matches!(external, External::Saved { .. }),
                "expected nothing saved, got {external:?}"
            );
        }
    }

    /// The start: the look, and the changes of the daemon's own apply, if it made one.
    async fn started(&mut self) {
        self.no_apply_after_one().await;
        self.nothing_saved().await;
    }
}

fn saved(external: &External, profile: &str, kind: SaveKind) -> bool {
    matches!(external, External::Saved { profile: p, kind: k } if p == profile && *k == kind)
}

/// The panel at 1280x720 beside `DP-1`: another layout of the user's own.
fn small_beside_resolved() -> ResolvedLayout {
    let mut layout = mirrored_resolved();
    layout.outputs.insert(
        ConnectorName::new("eDP-1"),
        small_panel().outputs[&MonitorId::Internal],
    );
    layout
        .outputs
        .insert(ConnectorName::new("DP-1"), enabled(1280, false));
    layout
}

fn small_beside() -> Layout {
    Layout {
        outputs: [
            (
                MonitorId::Internal,
                small_panel().outputs[&MonitorId::Internal],
            ),
            (external_monitor(), enabled(1280, false)),
        ]
        .into(),
    }
}

// --- Saved ------------------------------------------------------------------------------

#[test]
fn a_layout_changed_by_hand_replaces_the_layout_of_the_setups_profile() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;

        // `xrandr` run by hand.
        let changed = Instant::now();
        display.backend().apply(&mirrored_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(
            saved(&external, &profiles.docked, SaveKind::Replaced),
            "{external:?}"
        );
        assert!(
            changed.elapsed() >= 2 * DEBOUNCE,
            "saved {:?} after the change, before it stayed",
            changed.elapsed()
        );
        assert_eq!(layout_of(&dir, &profiles.docked), mirrored());
        // Nothing applied over it, and it is not saved again.
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert!(shows(&display, &mirrored_resolved()));
        assert_eq!(
            daemon.setup().profile.as_deref(),
            Some(profiles.docked.as_str())
        );
    });
}

#[test]
fn a_layout_changed_by_hand_on_a_setup_without_a_profile_gets_one() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.started().await;
        assert!(store_files(&dir).is_empty());

        display.backend().apply(&mirrored_resolved()).unwrap();
        let external = daemon.external().await;
        let External::Saved {
            profile,
            kind: SaveKind::Created,
        } = external
        else {
            panic!("expected a profile created, got {external:?}");
        };
        assert_eq!(layout_of(&dir, &profile), mirrored());
        let loaded = store(&dir).profiles().load(&profile).unwrap().value;
        assert_eq!(loaded.fingerprint, fingerprint_of(&dir, &display));
        // Recorded as the setup's profile, but as no choice of the user's.
        let setup = fingerprint_of(&dir, &display);
        assert_eq!(
            store(&dir).choice(&setup).as_deref(),
            Some(profile.as_str())
        );
        assert_eq!(store(&dir).times_chosen(&setup), Some(0));
        // `status` names the new profile.
        assert_eq!(daemon.setup().profile.as_deref(), Some(profile.as_str()));
    });
}

#[test]
fn an_xrandr_run_output_by_output_is_saved_once_it_is_finished() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;

        // The first step settles, but the second comes before it stayed.
        display.backend().apply(&mirrored_resolved()).unwrap();
        tokio::time::sleep(DEBOUNCE + DEBOUNCE / 2).await;
        display.backend().apply(&small_beside_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(
            saved(&external, &profiles.docked, SaveKind::Replaced),
            "{external:?}"
        );
        assert_eq!(layout_of(&dir, &profiles.docked), small_beside());
        daemon.nothing_saved().await;
    });
}

#[test]
fn with_no_debounce_an_xrandr_run_output_by_output_is_still_saved_once() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        let config = display_config(dir.path(), &display);
        let mut daemon = Daemon::start_debounced(config, pause, events, Duration::ZERO).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;

        // `debounce_ms = 0`: each step settles at once, but the first has not stayed.
        display.backend().apply(&mirrored_resolved()).unwrap();
        // A fixed time, shorter than any `STAY_MIN` that is worth having.
        tokio::time::sleep(Duration::from_millis(50)).await;
        display.backend().apply(&small_beside_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(
            saved(&external, &profiles.docked, SaveKind::Replaced),
            "{external:?}"
        );
        assert_eq!(layout_of(&dir, &profiles.docked), small_beside());
        daemon.nothing_saved().await;
    });
}

#[test]
fn with_several_profiles_the_preferred_one_is_replaced() {
    let dir = TempDir::new();
    let display = laptop_only();
    let setup = fingerprint_of(&dir, &display);
    put_profile(&dir, "a-first", &setup, extended());
    put_profile(&dir, "b-chosen", &setup, extended());
    choose(&dir, &setup, "b-chosen");
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied("b-chosen").await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;

        display.backend().apply(&mirrored_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(
            saved(&external, "b-chosen", SaveKind::Replaced),
            "{external:?}"
        );
        assert_eq!(layout_of(&dir, "b-chosen"), mirrored());
        assert_eq!(layout_of(&dir, "a-first"), extended());
    });
}

#[test]
fn a_layout_saved_by_the_daemon_counts_no_choice_of_the_users() {
    let dir = TempDir::new();
    let display = laptop_only();
    let setup = fingerprint_of(&dir, &display);
    put_profile(&dir, "a-first", &setup, extended());
    put_profile(&dir, "b-chosen", &setup, extended());
    // Chosen twice by the user (R-PROF-9); the window manager task watches the count.
    store(&dir).choose(&setup, "b-chosen").unwrap();
    store(&dir).choose(&setup, "b-chosen").unwrap();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied("b-chosen").await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;

        display.backend().apply(&mirrored_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(
            saved(&external, "b-chosen", SaveKind::Replaced),
            "{external:?}"
        );
        assert_eq!(store(&dir).choice(&setup).as_deref(), Some("b-chosen"));
        assert_eq!(store(&dir).times_chosen(&setup), Some(2));
    });
}

// --- Never saved: the daemon's own changes ----------------------------------------------

#[test]
fn an_apply_a_client_asked_for_without_saving_is_not_saved_as_external() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        daemon.client_apply(mirrored()).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert!(shows(&display, &mirrored_resolved()));
        assert_eq!(store_files(&dir), before);
    });
}

#[test]
fn an_unconfirmed_trial_is_never_saved_nor_its_revert() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        let params = TrialApplyParams {
            target: Target::Layout { layout: mirrored() },
            timeout_secs: 60,
            expect: None,
        };
        let response = daemon.applies.trial_apply(1, params).await;
        assert!(
            matches!(response, crate::protocol::Response::Ok { .. }),
            "{response:?}"
        );
        // Well past the settle time, the trial still running.
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(shows(&display, &mirrored_resolved()));
        assert!(daemon.applies.trial_running());
        assert_eq!(store_files(&dir), before);
        // Its time runs out and it is taken back.
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert!(!daemon.applies.trial_running());
        assert!(shows(&display, &extended_resolved()));
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);
    });
}

#[test]
fn a_trial_taken_back_by_revert_is_not_saved() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        let params = TrialApplyParams {
            target: Target::Layout { layout: mirrored() },
            timeout_secs: 60,
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        tokio::time::sleep(2 * DEBOUNCE + POLL).await;
        daemon.applies.revert(2).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert!(shows(&display, &extended_resolved()));
        assert_eq!(store_files(&dir), before);
    });
}

#[test]
fn the_rescue_of_a_dark_screen_is_not_saved_nor_the_dark_screen() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        display.switch_off_all();
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);
        // The rescue lit one output.
        let outputs = display.backend().query().unwrap();
        assert!(outputs.iter().any(|output| output.current.is_enabled()));
    });
}

/// A hook that changes the layout, as `xrandr` in a `pre_apply` hook does: to the next of
/// `layouts` each time it runs, the last one again when none is left. From its second run on
/// it also deletes the profile `deletes`, if one is given.
#[derive(Clone)]
struct LayoutHook {
    display: FakeDisplay,
    layouts: Arc<Mutex<Vec<ResolvedLayout>>>,
    deletes: Option<(ProfileStore, String)>,
    runs: Arc<Mutex<u32>>,
}

impl ProcessRunner for LayoutHook {
    fn run(&self, _spec: &CommandSpec, _timeout: Duration) -> std::io::Result<ProcessResult> {
        let layout = {
            let mut layouts = self.layouts.lock().unwrap();
            if layouts.len() > 1 {
                layouts.remove(0)
            } else {
                layouts[0].clone()
            }
        };
        self.display.backend().apply(&layout).unwrap();
        let runs = {
            let mut runs = self.runs.lock().unwrap();
            *runs += 1;
            *runs
        };
        if let Some((store, name)) = &self.deletes
            && runs > 1
        {
            let _ = store.profiles().delete(name);
        }
        Ok(ProcessResult {
            finish: Finish::Exited(Some(0)),
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
        })
    }
}

#[test]
fn a_layout_a_hook_made_is_not_saved_though_nothing_was_applied() {
    let dir = TempDir::new();
    let display = laptop_only();
    put_profile(&dir, "docked", &fingerprint_of(&dir, &display), extended());
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["xrandr-by-hook".to_owned()];
    config.runner = Box::new(LayoutHook {
        display: display.clone(),
        layouts: Arc::new(Mutex::new(vec![
            mirrored_resolved(),
            small_beside_resolved(),
        ])),
        // So the client's apply below stops after its hook: the profile is gone.
        deletes: Some((store(&dir), "docked".to_owned())),
        runs: Arc::default(),
    });
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        daemon.applied("docked").await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert!(shows(&display, &extended_resolved()));

        // A client's apply, no look: the hook changes the layout and nothing is applied.
        let params = ApplyParams {
            target: Target::Profile {
                name: "docked".to_owned(),
            },
            save: false,
        };
        let response = daemon.applies.apply(1, params).await;
        assert!(
            !matches!(response, crate::protocol::Response::Ok { .. }),
            "{response:?}"
        );
        assert!(
            shows(&display, &small_beside_resolved()),
            "the hook's second layout"
        );
        // A change event that changes nothing, on the same setup: the check runs.
        display.swap_edid(&ConnectorName::new("DP-1"), edid(1));
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert!(
            store_files(&dir).is_empty(),
            "{:?}",
            store_files(&dir).keys()
        );
    });
}

#[test]
fn what_a_monitor_plugged_out_and_in_leaves_on_screen_is_not_saved() {
    let dir = TempDir::new();
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.started().await;
        // Out and in again within the debounce: the same setup, and the monitor comes
        // back off.
        display.disconnect(&ConnectorName::new("DP-1"));
        display.connect(monitor_1());
        let _ = daemon.look().await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let outputs = display.backend().query().unwrap();
        let monitor = outputs
            .iter()
            .find(|output| output.connector.as_str() == "DP-1");
        assert!(monitor.is_some_and(|output| !output.current.is_enabled()));
        assert!(store_files(&dir).is_empty());
    });
}

#[test]
fn what_a_replug_left_on_screen_is_not_saved_at_a_later_change_event() {
    let dir = TempDir::new();
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.started().await;
        // Out and in again: the same setup, no profile, nothing applied, and the monitor
        // comes back off.
        display.disconnect(&ConnectorName::new("DP-1"));
        display.connect(monitor_1());
        let _ = daemon.look().await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        // A change event that changes nothing (the EDID read again) is no reason to take
        // what the replug left as the user's layout.
        display.swap_edid(&ConnectorName::new("DP-1"), edid(1));
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert!(store_files(&dir).is_empty());
    });
}

// --- Never saved: what may not be ---------------------------------------------------------

#[test]
fn nothing_is_saved_with_auto_save_off() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    config.settings.auto_save = false;
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        display.backend().apply(&mirrored_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(
            matches!(external, External::Ignored(Ignored::AutoSaveOff)),
            "{external:?}"
        );
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);
    });
}

#[test]
fn nothing_is_saved_while_a_profile_file_cannot_be_read() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        std::fs::write(dir.path().join("config/profiles/broken.toml"), "[").unwrap();
        let before = store_files(&dir);

        display.backend().apply(&mirrored_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(
            matches!(&external, External::NotSaved(why) if why.contains("broken.toml")),
            "{external:?}"
        );
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);

        // It is not retried once the cause is gone, not even at a change event.
        std::fs::remove_file(dir.path().join("config/profiles/broken.toml")).unwrap();
        display.swap_edid(&ConnectorName::new("DP-1"), edid(1));
        daemon.nothing_saved().await;
        assert_eq!(layout_of(&dir, &profiles.docked), extended());
        // The next change is saved.
        display.backend().apply(&small_beside_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(
            saved(&external, &profiles.docked, SaveKind::Replaced),
            "{external:?}"
        );
    });
}

#[test]
fn nothing_is_saved_when_the_preferred_of_several_profiles_cannot_be_followed() {
    let dir = TempDir::new();
    let display = laptop_only();
    let setup = fingerprint_of(&dir, &display);
    put_profile(&dir, "a-first", &setup, extended());
    put_profile(&dir, "b-second", &setup, extended());
    choose(&dir, &setup, "gone");
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied("a-first").await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        display.backend().apply(&mirrored_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(matches!(external, External::NotSaved(_)), "{external:?}");
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);
    });
}

#[test]
fn a_change_seen_while_paused_is_never_saved_neither_then_nor_on_resume() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);
        assert!(shows(&display, &mirrored_resolved()));

        // A change made after the resume is the user's as before.
        display.backend().apply(&small_beside_resolved()).unwrap();
        let external = daemon.external().await;
        assert!(
            saved(&external, &profiles.docked, SaveKind::Replaced),
            "{external:?}"
        );
        assert_eq!(layout_of(&dir, &profiles.docked), small_beside());
    });
}

#[test]
fn a_change_made_while_paused_but_read_after_the_resume_is_not_saved() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        // Paused, changed and resumed before the loop reads the change: it came while
        // paused all the same.
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);
        assert!(shows(&display, &mirrored_resolved()));
    });
}

#[test]
fn a_change_that_settles_but_is_paused_before_it_stayed_is_not_saved() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        display.backend().apply(&mirrored_resolved()).unwrap();
        tokio::time::sleep(DEBOUNCE + DEBOUNCE / 2).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        let external = daemon.external().await;
        assert!(
            matches!(external, External::Ignored(Ignored::Paused)),
            "{external:?}"
        );
        daemon.pause.resume().unwrap();
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);
    });
}

#[test]
fn a_change_made_during_a_trial_waits_for_its_end() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        let params = TrialApplyParams {
            target: Target::Layout { layout: mirrored() },
            timeout_secs: 60,
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        tokio::time::sleep(2 * DEBOUNCE).await;
        // By hand, over the trial: nothing is saved while it runs.
        display.backend().apply(&small_beside_resolved()).unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(store_files(&dir), before);
        // Its time runs out: taken back, so nothing of it stays.
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert!(!daemon.applies.trial_running());
        daemon.nothing_saved().await;
        assert!(shows(&display, &extended_resolved()));
        assert_eq!(store_files(&dir), before);
    });
}

#[test]
fn a_lid_closing_before_the_change_stayed_saves_nothing() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    let (mut lid, changes) = super::lid::Lid::open(&mut config);
    in_virtual_time(async {
        let mut daemon = Daemon::start_watching(config, Some(changes)).await;
        daemon.applied(&profiles.docked).await;
        daemon.no_apply().await;
        daemon.nothing_saved().await;
        let before = store_files(&dir);

        display.backend().apply(&mirrored_resolved()).unwrap();
        // Settled, and not yet stayed; the display says nothing about the lid.
        tokio::time::sleep(DEBOUNCE + DEBOUNCE / 2).await;
        lid.set(LidReading::Lid(LidState::Closed));
        daemon.nothing_saved().await;
        assert_eq!(store_files(&dir), before);
    });
}

// --- What is a layout worth saving ------------------------------------------------------

#[test]
fn a_layout_with_no_output_lit_or_a_mode_not_offered_is_not_worth_saving() {
    let lit = laptop_only().backend().query().unwrap();
    assert_eq!(unsaveable(&lit, OPEN), None);

    let mut dark = lit.clone();
    for output in &mut dark {
        output.current = OutputConfig::Disabled;
    }
    assert_eq!(unsaveable(&dark, OPEN), Some("no output is lit"));

    // The panel alone lit behind a closed lid, while the monitor could be used.
    let closed = Some(LidReading::Lid(LidState::Closed));
    assert_eq!(unsaveable(&lit, closed), Some("no output is lit"));
    let mut external = lit.clone();
    for output in &mut external {
        output.current = if output.connector.is_internal() {
            OutputConfig::Disabled
        } else {
            enabled(0, true)
        };
    }
    assert_eq!(unsaveable(&external, closed), None);

    let mut unoffered = lit;
    for output in &mut unoffered {
        if let OutputConfig::Enabled(settings) = &mut output.current {
            settings.mode = RequestedMode::from(mode(2560, 1440));
        }
    }
    assert_eq!(
        unsaveable(&unoffered, OPEN),
        Some("an output shows a mode it does not offer")
    );
}

// --- Random sequences ---------------------------------------------------------------------

/// A small deterministic generator, so a failing sequence can be run again by its seed.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }

    fn wait(&mut self) -> Duration {
        Duration::from_millis(self.below(4 * 500))
    }
}

fn two(edp: OutputConfig, dp: OutputConfig) -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (ConnectorName::new("eDP-1"), edp),
            (ConnectorName::new("DP-1"), dp),
        ]
        .into(),
    }
}

/// `layout` by monitor, as a profile holds it.
fn by_monitor(layout: &ResolvedLayout) -> Layout {
    Layout {
        outputs: layout
            .outputs
            .iter()
            .map(|(connector, config)| {
                let monitor = if connector.as_str() == "eDP-1" {
                    MonitorId::Internal
                } else {
                    external_monitor()
                };
                (monitor, *config)
            })
            .collect(),
    }
}

/// Random sequences of changes by hand (some stay, some are changed again or paused over
/// before they stayed), applies a client asked for without saving, trials taken back or
/// timed out, pause and resume, the monitor plugged out and in (also coming back without
/// the mode its profile wants, so that the look applies nothing), and change events that
/// change nothing. The invariant: the profile only ever holds its first
/// layout or a layout made by hand that stayed on screen, unpaused, for the debounce time
/// twice over; no other profile is made.
#[test]
fn a_profile_changes_only_after_a_layout_made_by_hand_stayed() {
    // Made by hand only.
    let by_hand = [
        mirrored_resolved(),
        small_beside_resolved(),
        two(OutputConfig::Disabled, enabled(0, true)),
    ];
    // Applied through the daemon only.
    let by_daemon = [
        two(enabled(0, true), OutputConfig::Disabled),
        two(enabled(1920, false), enabled(0, true)),
    ];
    // The least a change can have stayed when it is saved: it settled `DEBOUNCE` after it
    // was seen, and stayed `DEBOUNCE` more.
    let stayed_after = 2 * DEBOUNCE;
    // The monitor without the mode its profile wants: the look applies nothing.
    let mut small_monitor = monitor_1();
    small_monitor.modes = vec![mode(1280, 720)];
    small_monitor.preferred_mode = Some(mode(1280, 720));
    let mut saves = 0;
    let mut replugs_applying_nothing = 0;
    for seed in 1..=32 {
        let dir = TempDir::new();
        let profiles = save_profiles(&dir);
        let display = laptop_only();
        let mut random = Lcg(seed);
        in_virtual_time(async {
            let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
            daemon.applied(&profiles.docked).await;
            daemon.no_apply().await;
            let names: Vec<String> = store(&dir)
                .profiles()
                .list()
                .unwrap()
                .items
                .iter()
                .map(|stored| stored.value.name.clone())
                .collect();
            let mut allowed = vec![extended()];
            let mut paused = false;
            // The layout last made by hand while not paused, and when, while nothing else
            // touched the display or paused the daemon since.
            let mut shown: Option<(ResolvedLayout, Instant)> = None;
            let mut steps = Vec::new();
            for _ in 0..30 {
                let action = random.below(9);
                steps.push(action);
                match action {
                    0 | 1 => {
                        let layout = by_hand[random.below(3) as usize].clone();
                        // The same layout again is no change: it stays as long as it did.
                        if !shows(&display, &layout) {
                            display.backend().apply(&layout).unwrap();
                            shown = (!paused).then(|| (layout, Instant::now()));
                        }
                    }
                    2 => {
                        let layout = &by_daemon[random.below(2) as usize];
                        let params = ApplyParams {
                            target: Target::Layout {
                                layout: by_monitor(layout),
                            },
                            save: false,
                        };
                        daemon.applies.apply(1, params).await;
                        shown = None;
                    }
                    3 => {
                        let layout = &by_daemon[random.below(2) as usize];
                        let params = TrialApplyParams {
                            target: Target::Layout {
                                layout: by_monitor(layout),
                            },
                            timeout_secs: 1 + random.below(2) as u32,
                            expect: None,
                        };
                        daemon.applies.trial_apply(1, params).await;
                        shown = None;
                        tokio::time::sleep(random.wait()).await;
                        if random.below(2) == 0 {
                            daemon.applies.revert(2).await;
                        } else {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                    }
                    4 if !paused => {
                        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
                        paused = true;
                        shown = None;
                    }
                    4 | 5 if paused => {
                        daemon.pause.resume().unwrap();
                        paused = false;
                    }
                    6 => {
                        display.disconnect(&ConnectorName::new("DP-1"));
                        display.connect(monitor_1());
                        shown = None;
                    }
                    7 => display.swap_edid(&ConnectorName::new("DP-1"), edid(1)),
                    8 => {
                        while daemon.looks.try_recv().is_ok() {}
                        display.disconnect(&ConnectorName::new("DP-1"));
                        display.connect(small_monitor.clone());
                        shown = None;
                        tokio::time::sleep(3 * DEBOUNCE).await;
                        // What the replug left is not the user's, whatever is heard next.
                        display.swap_edid(&ConnectorName::new("DP-1"), edid(1));
                        tokio::time::sleep(3 * DEBOUNCE).await;
                        let mut failed = false;
                        while let Ok(look) = daemon.looks.try_recv() {
                            assert!(
                                !matches!(look, Ok(Matched::Applied { .. })),
                                "seed {seed}, steps {steps:?}: applied {look:?}"
                            );
                            failed |= look.is_err();
                        }
                        replugs_applying_nothing += u32::from(failed);
                        display.disconnect(&ConnectorName::new("DP-1"));
                        display.connect(monitor_1());
                    }
                    _ => {}
                }
                tokio::time::sleep(random.wait()).await;
                if let Some((layout, at)) = &shown
                    && at.elapsed() >= stayed_after
                {
                    allowed.push(by_monitor(layout));
                }
                let listed: Vec<String> = store(&dir)
                    .profiles()
                    .list()
                    .unwrap()
                    .items
                    .iter()
                    .map(|stored| stored.value.name.clone())
                    .collect();
                assert_eq!(listed, names, "seed {seed}, steps {steps:?}");
                let held = layout_of(&dir, &profiles.docked);
                if held != extended() {
                    saves += 1;
                }
                assert!(
                    allowed.contains(&held),
                    "seed {seed}, steps {steps:?}: the profile holds {held:?}"
                );
            }
            daemon.stop();
        });
    }
    assert!(saves > 0, "the sequences saved nothing at all");
    assert!(
        replugs_applying_nothing > 0,
        "no replug's look failed to apply"
    );
}
