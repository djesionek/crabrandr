//! The match-and-apply loop against the fake display, with scripted event sequences, in
//! virtual time: no test sleeps in real time but the one for the thread that forwards the
//! display's changes.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};

use crabrandr_core::{
    backend::{DisplayBackend, fake::FakeDisplay},
    identity::identify,
    lid::{LidReading, LidState},
    model::{
        Connection, ConnectorName, Edid, Layout, MonitorId, Output, OutputConfig, OutputSettings,
        Position, ResolvedLayout,
    },
    recovery,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::{
    daemon::{DisplayConfig, PauseState},
    engine::{ApplyRequest, Engine, LayoutSource, SaveResult, Settings, SystemClock},
    hooks::{CommandSpec, Finish, ProcessResult, ProcessRunner},
    protocol::{PAUSE_WAIT, Target, TrialApplyParams},
    testutil::{
        HANG_GUARD, HookRecorder, TempDir, display_config, edid, enabled, extended,
        extended_resolved, external_monitor, laptop_only, mode,
    },
};

/// How much virtual time a scenario may take before it counts as hung.
const VIRTUAL_LIMIT: Duration = Duration::from_secs(3600);
const DEBOUNCE: Duration = Duration::from_millis(500);
/// How often the loop looks for the fake display's changes, in virtual time.
const POLL: Duration = Duration::from_millis(10);
/// A wait long enough for anything due to have happened.
const QUIET: Duration = Duration::from_secs(10);
const OPEN: Option<LidReading> = Some(LidReading::Lid(LidState::Open));

fn in_virtual_time<F: Future>(scenario: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(VIRTUAL_LIMIT, scenario)
            .await
            .unwrap_or_else(|_| {
                panic!("the scenario did not finish within {VIRTUAL_LIMIT:?} of virtual time")
            })
    })
}

// --- Setups, layouts, profiles ------------------------------------------------------------

fn output(name: &str, edid: Option<Edid>, current: OutputConfig) -> Output {
    Output {
        connector: ConnectorName::new(name),
        connection: Connection::Connected,
        modes: vec![mode(1280, 720), mode(1920, 1080)],
        preferred_mode: Some(mode(1920, 1080)),
        current,
        edid,
    }
}

fn panel() -> Output {
    output("eDP-1", None, enabled(0, true))
}

fn monitor_1() -> Output {
    output("DP-1", Some(edid(1)), OutputConfig::Disabled)
}

fn monitor_2() -> Output {
    output("DP-2", Some(edid(2)), OutputConfig::Disabled)
}

/// The laptop alone.
fn panel_only() -> FakeDisplay {
    FakeDisplay::new([panel()])
}

/// The laptop with both external monitors, off.
fn with_both() -> FakeDisplay {
    FakeDisplay::new([panel(), monitor_1(), monitor_2()])
}

/// The panel alone at 1280x720: not what [`panel`] shows.
fn small_panel() -> Layout {
    Layout {
        outputs: [(
            MonitorId::Internal,
            OutputConfig::Enabled(OutputSettings {
                mode: mode(1280, 720).into(),
                position: Position { x: 0, y: 0 },
                rotation: Default::default(),
                reflection: Default::default(),
                scale: Default::default(),
                primary: true,
            }),
        )]
        .into(),
    }
}

fn small_panel_resolved() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [(
            ConnectorName::new("eDP-1"),
            small_panel().outputs[&MonitorId::Internal],
        )]
        .into(),
    }
}

/// Panel, then `DP-1` (primary), then `DP-2`.
fn three() -> Layout {
    let second = identify(
        &ConnectorName::new("DP-2"),
        Some(&edid(2)),
        Some(&mode(1920, 1080)),
        false,
    )
    .id;
    Layout {
        outputs: [
            (MonitorId::Internal, enabled(0, false)),
            (external_monitor(), enabled(1920, true)),
            (second, enabled(3840, false)),
        ]
        .into(),
    }
}

fn three_resolved() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (ConnectorName::new("eDP-1"), enabled(0, false)),
            (ConnectorName::new("DP-1"), enabled(1920, true)),
            (ConnectorName::new("DP-2"), enabled(3840, false)),
        ]
        .into(),
    }
}

/// Saves `layout` as the profile of the setup `setup` shows, as a user's apply does, and
/// returns its name.
fn save_profile(dir: &TempDir, setup: &FakeDisplay, layout: Layout) -> String {
    let mut engine = Engine::new(
        dir.path().join("config"),
        dir.path().join("scratch"),
        Settings::default(),
        Box::new(SystemClock),
    );
    let request = ApplyRequest {
        source: LayoutSource::Layout(layout),
        save: true,
        lid: OPEN,
    };
    match engine.apply(&mut setup.backend(), &request).unwrap().saved {
        SaveResult::Created(name) => name,
        other => panic!("not saved: {other:?}"),
    }
}

/// The profiles of the panel alone ([`small_panel`]), of the panel with `DP-1`
/// ([`extended`]) and of the panel with both monitors ([`three`]).
struct Profiles {
    alone: String,
    docked: String,
    both: String,
}

fn save_profiles(dir: &TempDir) -> Profiles {
    Profiles {
        alone: save_profile(dir, &panel_only(), small_panel()),
        docked: save_profile(dir, &laptop_only(), extended()),
        both: save_profile(dir, &with_both(), three()),
    }
}

fn shows(display: &FakeDisplay, layout: &ResolvedLayout) -> bool {
    recovery::shows(&display.backend().query().unwrap(), layout)
}

// --- The daemon under test ----------------------------------------------------------------

/// The apply path and the loop on a fake display, with what they report.
struct Daemon {
    applies: Applies,
    pause: PauseState,
    looks: mpsc::UnboundedReceiver<Look>,
    heard: mpsc::Receiver<Arc<[u8]>>,
}

impl Daemon {
    async fn start(config: DisplayConfig) -> Self {
        let events = Events::default();
        Self::start_with(config, PauseState::in_memory(events.clone()), events).await
    }

    async fn start_with(config: DisplayConfig, pause: PauseState, events: Events) -> Self {
        let (queue, heard) = mpsc::channel(256);
        events.subscribe(queue, Arc::new(Notify::new()));
        let applies = Applies::start(config, events.clone(), pause.clone()).await;
        let (sender, looks) = mpsc::unbounded_channel();
        let config = MatchConfig { debounce: DEBOUNCE };
        let matching =
            MatchLoop::new(applies.clone(), events, config).observed(Intake::Poll(POLL), sender);
        tokio::spawn(matching.run());
        Self {
            applies,
            pause,
            looks,
            heard,
        }
    }

    /// Waits for the next look.
    async fn look(&mut self) -> Look {
        self.looks.recv().await.expect("the loop stopped")
    }

    /// Waits for the next look, which must have applied `profile`.
    async fn applied(&mut self, profile: &str) {
        let look = self.look().await;
        assert!(
            matches!(&look, Ok(Matched::Applied { profile: Some(name), .. }) if name == profile),
            "expected `{profile}` applied, got {look:?}"
        );
    }

    /// Asserts that no look comes within [`QUIET`].
    async fn quiet(&mut self) {
        if let Ok(look) = tokio::time::timeout(QUIET, self.looks.recv()).await {
            panic!("expected no look, got {look:?}");
        }
    }

    /// The daemon's events published so far and not yet taken.
    fn events(&mut self) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok(line) = self.heard.try_recv() {
            events.push(serde_json::from_slice(&line).unwrap());
        }
        events
    }
}

fn applied_by_daemon(profile: &str) -> Value {
    json!({"event": "applied", "by": "daemon", "profile": profile})
}

// --- Scenarios ----------------------------------------------------------------------------

#[test]
fn on_start_the_profile_of_the_setup_is_applied_without_saving() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        assert!(shows(&display, &extended_resolved()));
        assert_eq!(daemon.events(), [applied_by_daemon(&profiles.docked)]);
        assert_eq!(save_profiles_count(&dir), 3, "nothing saved");
    });
}

fn save_profiles_count(dir: &TempDir) -> usize {
    crabrandr_core::store::ProfileStore::new(dir.path().join("config"))
        .profiles()
        .list()
        .unwrap()
        .items
        .len()
}

#[test]
fn the_daemons_own_apply_does_not_lead_to_another() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.docked).await;
        // The apply changed outputs, and the display said so: those changes settle, and
        // the setup is the one just seen, so nothing is looked at again.
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        daemon.quiet().await;
        assert_eq!(display.applied(), [extended_resolved()]);
    });
}

#[test]
fn nothing_is_applied_when_the_layout_already_equals_the_profiles() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();
    let hooks = HookRecorder::default();
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.hooks.post_apply = vec!["post".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(
            matches!(&look, Ok(Matched::AlreadyShown { profile }) if *profile == profiles.docked),
            "{look:?}"
        );
        daemon.quiet().await;
        assert_eq!(display.applied().len(), 1, "only the test's own apply");
        assert!(
            hooks.calls().is_empty(),
            "no hook runs: {:?}",
            hooks.calls()
        );
        assert_eq!(daemon.events(), Vec::<Value>::new());
    });
}

#[test]
fn each_settled_hotplug_applies_the_profile_of_the_new_setup() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied(&profiles.alone).await;
        assert!(shows(&display, &small_panel_resolved()));
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");

        let plugged = Instant::now();
        display.connect(monitor_1());
        daemon.applied(&profiles.docked).await;
        let waited = plugged.elapsed();
        assert!(
            waited >= DEBOUNCE && waited < DEBOUNCE + 2 * POLL,
            "applied {waited:?} after the plug"
        );
        assert!(shows(&display, &extended_resolved()));

        // Its own changes, then the monitor goes.
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        display.disconnect(&ConnectorName::new("DP-1"));
        daemon.applied(&profiles.alone).await;
        assert!(shows(&display, &small_panel_resolved()));
    });
}

#[test]
fn a_burst_of_hotplug_events_applies_once_for_the_setup_it_ends_in() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = panel_only();
    display.backend().apply(&small_panel_resolved()).unwrap();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");

        // A dock that reports its monitors one by one, and one that comes and goes.
        let step = DEBOUNCE / 2;
        display.connect(monitor_1());
        tokio::time::sleep(step).await;
        display.connect(monitor_2());
        tokio::time::sleep(step).await;
        display.disconnect(&ConnectorName::new("DP-2"));
        tokio::time::sleep(step).await;
        display.connect(monitor_2());
        let last = Instant::now();

        daemon.applied(&profiles.both).await;
        assert!(
            last.elapsed() >= DEBOUNCE,
            "applied before the burst settled"
        );
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        daemon.quiet().await;
        assert_eq!(
            display.applied(),
            [small_panel_resolved(), three_resolved()]
        );
        assert_eq!(daemon.events(), [applied_by_daemon(&profiles.both)]);
    });
}

#[test]
fn a_monitor_plugged_out_and_in_again_gets_its_profile_back() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");

        // Out and in again within one burst: the same setup, but the monitor came back off.
        display.disconnect(&ConnectorName::new("DP-1"));
        tokio::time::sleep(DEBOUNCE / 5).await;
        display.connect(monitor_1());
        daemon.applied(&profiles.docked).await;
        assert!(shows(&display, &extended_resolved()));
    });
}

/// Records every hook and unplugs `DP-1` in the first `pre_apply` hook.
#[derive(Clone)]
struct UnplugOnce {
    display: FakeDisplay,
    done: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl ProcessRunner for UnplugOnce {
    fn run(&self, spec: &CommandSpec, _timeout: Duration) -> std::io::Result<ProcessResult> {
        let hook = spec.env["CRABRANDR_HOOK"].clone();
        if hook == "pre_apply" && !self.done.swap(true, SeqCst) {
            self.display.disconnect(&ConnectorName::new("DP-1"));
        }
        self.calls.lock().unwrap().push(hook);
        Ok(exited())
    }
}

fn exited() -> ProcessResult {
    ProcessResult {
        finish: Finish::Exited(Some(0)),
        stdout: Vec::new(),
        stderr: Vec::new(),
        truncated: false,
    }
}

#[test]
fn a_profile_is_not_applied_to_a_setup_that_changed_before_the_apply_started() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    let runner = UnplugOnce {
        display: display.clone(),
        done: Arc::default(),
        calls: Arc::default(),
    };
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(runner.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(
            matches!(&look, Ok(Matched::SetupChanged { profile }) if *profile == profiles.docked),
            "{look:?}"
        );
        // The unplug is reported, settles, and the profile of what is left is applied.
        daemon.applied(&profiles.alone).await;
        assert_eq!(display.applied(), [small_panel_resolved()]);
        assert_eq!(*runner.calls.lock().unwrap(), ["pre_apply", "pre_apply"]);
    });
}

#[test]
fn while_paused_a_change_is_seen_and_nothing_applied() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = panel_only();
    display.backend().apply(&small_panel_resolved()).unwrap();
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        pause.pause(PAUSE_WAIT).await.unwrap();
        let mut daemon =
            Daemon::start_with(display_config(dir.path(), &display), pause, events).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");

        display.connect(monitor_1());
        let look = daemon.look().await;
        assert!(
            matches!(look, Err(AutoApplyError::Engine(EngineError::NotStarted))),
            "{look:?}"
        );
        assert_eq!(display.applied(), [small_panel_resolved()]);

        // Resuming applies nothing by itself; the next setup change does.
        daemon.pause.resume().unwrap();
        daemon.quiet().await;
        assert_eq!(display.applied(), [small_panel_resolved()]);
        display.connect(monitor_2());
        daemon.applied(&profiles.both).await;
        assert!(shows(&display, &three_resolved()));
    });
}

/// Pauses the daemon from inside the `pre_apply` hook, as a user who runs `crabrandr pause`
/// while the hook runs. It does not wait for permits: virtual time stands still while the
/// hook runs, so a permit held over the hook would make that wait endless.
struct PauseInHook(PauseState);

impl ProcessRunner for PauseInHook {
    fn run(&self, _spec: &CommandSpec, _timeout: Duration) -> std::io::Result<ProcessResult> {
        let paused = tokio::runtime::Handle::current().block_on(self.0.pause(Duration::ZERO));
        assert!(
            paused.is_ok(),
            "a permit was held over the hook: {paused:?}"
        );
        Ok(exited())
    }
}

#[test]
fn the_permit_is_taken_right_before_the_apply_so_a_pause_during_the_hooks_stops_it() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        let mut config = display_config(dir.path(), &display);
        config.hooks.pre_apply = vec!["pre".to_owned()];
        config.runner = Box::new(PauseInHook(pause.clone()));
        let mut daemon = Daemon::start_with(config, pause, events).await;
        let look = daemon.look().await;
        assert!(
            matches!(look, Err(AutoApplyError::Engine(EngineError::NotStarted))),
            "{look:?}"
        );
        assert!(display.applied().is_empty());
        assert!(daemon.pause.is_paused());
    });
}

#[test]
fn a_change_during_a_trial_is_applied_once_the_trial_has_ended() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");

        let params = TrialApplyParams {
            target: Target::Layout {
                layout: small_panel(),
            },
            timeout_secs: 60,
        };
        daemon.applies.trial_apply(1, params).await;
        assert!(daemon.applies.trial_running());
        display.connect(monitor_2());
        daemon.quiet().await;
        assert_eq!(display.applied().len(), 2, "the test's apply and the trial");

        daemon.events();
        daemon.applies.revert(2).await;
        daemon.applied(&profiles.both).await;
        assert_eq!(
            daemon.events(),
            [
                json!({"event": "trial_ended", "outcome": "reverted"}),
                applied_by_daemon(&profiles.both),
            ]
        );
        assert!(shows(&display, &three_resolved()));
    });
}

/// Connects to `display` once `fails` tries failed, recording when each try was made.
fn flaky_connect(
    config: &mut DisplayConfig,
    display: &FakeDisplay,
    fails: Arc<AtomicUsize>,
) -> Arc<Mutex<Vec<Instant>>> {
    let tries = Arc::new(Mutex::new(Vec::new()));
    let (display, record) = (display.clone(), tries.clone());
    config.connect = Box::new(move || {
        record.lock().unwrap().push(Instant::now());
        let left = fails.load(SeqCst);
        if left > 0 {
            fails.store(left - 1, SeqCst);
            anyhow::bail!("cannot connect to the X server");
        }
        Ok(Box::new(display.backend()) as Box<dyn DisplayBackend>)
    });
    tries
}

/// The seconds from `start` to each of `tries`.
fn seconds(start: Instant, tries: &[Instant]) -> Vec<u64> {
    tries.iter().map(|at| (*at - start).as_secs()).collect()
}

#[test]
fn a_display_not_reachable_at_start_is_tried_again_with_a_backoff() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    let tries = flaky_connect(&mut config, &display, Arc::new(AtomicUsize::new(8)));
    in_virtual_time(async {
        let start = Instant::now();
        let mut daemon = Daemon::start(config).await;
        daemon.applied(&profiles.docked).await;
        // The start's own try, the loop's at once, then waits of 1, 2, 4, 8, 16, 30 and 30 s.
        assert_eq!(
            seconds(start, &tries.lock().unwrap()),
            [0, 0, 1, 3, 7, 15, 31, 61, 91]
        );
        assert!(shows(&display, &extended_resolved()));
    });
}

#[test]
fn a_lost_connection_is_restored_and_the_setup_looked_at_again() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();
    let mut config = display_config(dir.path(), &display);
    let fails = Arc::new(AtomicUsize::new(0));
    let tries = flaky_connect(&mut config, &display, fails.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");

        // The display goes away, a monitor is plugged in while nobody listens, and the
        // first two tries to connect again fail.
        fails.store(2, SeqCst);
        let lost = Instant::now();
        display.drop_connection();
        display.connect(monitor_2());
        daemon.applied(&profiles.both).await;
        assert!(shows(&display, &three_resolved()));
        let after: Vec<u64> = seconds(lost, &tries.lock().unwrap()[1..]);
        // 1 s after the loss the old connection is found gone, without a try to connect;
        // then tries 2, 4 and 8 s apart.
        assert_eq!(after, [3, 7, 15], "the tries after the loss");
    });
}

#[test]
fn the_forwarding_thread_hands_over_changes_until_delivery_ends() {
    let display = laptop_only();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut changes = Changes::new(display.backend().subscribe().unwrap(), Intake::Thread);
        display.connect(monitor_2());
        let next = tokio::time::timeout(HANG_GUARD, changes.next())
            .await
            .unwrap();
        assert_eq!(
            next.unwrap().unwrap(),
            BackendEvent::Connected(ConnectorName::new("DP-2"))
        );
        display.drop_connection();
        let next = tokio::time::timeout(HANG_GUARD, changes.next())
            .await
            .unwrap();
        assert!(matches!(next, Some(Err(BackendError::ConnectionLost(_)))));
        let end = tokio::time::timeout(HANG_GUARD, changes.next())
            .await
            .unwrap();
        assert!(end.is_none(), "{end:?}");
    });
}
