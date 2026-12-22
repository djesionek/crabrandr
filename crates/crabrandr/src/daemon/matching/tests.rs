//! The match-and-apply loop against the fake display, with scripted event sequences, in
//! virtual time: no test sleeps in real time but the one for the thread that forwards the
//! display's changes.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};

use crabrandr_core::{
    backend::{
        ApplyStep, DisplayBackend,
        fake::{FakeDisplay, Step},
    },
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
    protocol::{ApplyParams, PAUSE_WAIT, SetupStatus, Target, TrialApplyParams},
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

mod again;
mod chooser;
mod external;
mod lid;
mod notices;
mod rescue;
mod undock;
mod unknown;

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

/// The panel alone at 1920x1080: a layout of the user's own, not [`small_panel`].
fn full_panel_resolved() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [(ConnectorName::new("eDP-1"), enabled(0, true))].into(),
    }
}

/// The panel and `DP-1` showing the same: a layout of the user's own, not [`extended`].
fn mirrored() -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, enabled(0, true)),
            (external_monitor(), enabled(0, false)),
        ]
        .into(),
    }
}

fn mirrored_resolved() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (ConnectorName::new("eDP-1"), enabled(0, true)),
            (ConnectorName::new("DP-1"), enabled(0, false)),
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
    save_profile_with(dir, setup, layout, OPEN)
}

/// [`save_profile`] with the lid as `lid` says.
fn save_profile_with(
    dir: &TempDir,
    setup: &FakeDisplay,
    layout: Layout,
    lid: Option<LidReading>,
) -> String {
    let mut engine = Engine::new(
        dir.path().join("config"),
        dir.path().join("scratch"),
        Settings::default(),
        Box::new(SystemClock),
    );
    let request = ApplyRequest {
        source: LayoutSource::Layout(layout),
        save: true,
        lid,
        expect: None,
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
    /// What became of each layout made outside the daemon that stayed.
    externals: mpsc::UnboundedReceiver<External>,
    heard: mpsc::Receiver<Arc<[u8]>>,
    task: tokio::task::JoinHandle<()>,
}

impl Daemon {
    async fn start(config: DisplayConfig) -> Self {
        let events = Events::default();
        Self::start_with(config, PauseState::in_memory(events.clone()), events).await
    }

    async fn start_with(config: DisplayConfig, pause: PauseState, events: Events) -> Self {
        Self::launch(config, pause, events, None, None).await
    }

    async fn start_watching(config: DisplayConfig, lid: Option<crate::daemon::LidChanges>) -> Self {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        Self::launch(config, pause, events, lid, None).await
    }

    async fn start_debounced(
        config: DisplayConfig,
        pause: PauseState,
        events: Events,
        debounce: Duration,
    ) -> Self {
        Self::launch_debounced(config, pause, events, None, None, debounce).await
    }

    async fn launch(
        config: DisplayConfig,
        pause: PauseState,
        events: Events,
        lid: Option<crate::daemon::LidChanges>,
        chooser: Option<Arc<dyn crate::chooser::OpenChooser>>,
    ) -> Self {
        Self::launch_debounced(config, pause, events, lid, chooser, DEBOUNCE).await
    }

    async fn launch_debounced(
        config: DisplayConfig,
        pause: PauseState,
        events: Events,
        lid: Option<crate::daemon::LidChanges>,
        chooser: Option<Arc<dyn crate::chooser::OpenChooser>>,
        debounce: Duration,
    ) -> Self {
        let (queue, heard) = mpsc::channel(256);
        events.subscribe(queue, Arc::new(Notify::new()));
        let applies = Applies::start(config, events.clone(), pause.clone()).await;
        let (sender, looks) = mpsc::unbounded_channel();
        let (external, externals) = mpsc::unbounded_channel();
        let config = MatchConfig {
            debounce,
            lid,
            chooser,
        };
        let matching = MatchLoop::new(applies.clone(), events, config)
            .observed(Intake::Poll(POLL), sender)
            .externals(external);
        let task = tokio::spawn(matching.run());
        Self {
            applies,
            pause,
            looks,
            externals,
            heard,
            task,
        }
    }

    /// Stops the loop, as a daemon that exits.
    fn stop(self) {
        self.task.abort();
    }

    /// Waits until no look comes within [`QUIET`], asserting that none applied anything.
    async fn no_apply(&mut self) {
        while let Ok(look) = tokio::time::timeout(QUIET, self.looks.recv()).await {
            let look = look.expect("the loop stopped");
            assert!(
                !matches!(look, Ok(Matched::Applied { .. })),
                "expected nothing applied, got {look:?}"
            );
        }
    }

    /// Applies `layout` as a client does, without saving it.
    async fn client_apply(&self, layout: Layout) {
        let params = ApplyParams {
            target: Target::Layout { layout },
            save: false,
        };
        let response = self.applies.apply(1, params).await;
        assert!(
            matches!(response, crate::protocol::Response::Ok { .. }),
            "{response:?}"
        );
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

    /// Takes the look at start, which may apply, then waits for the ones its apply leads to.
    async fn no_apply_after_one(&mut self) {
        let _ = self.look().await;
        self.no_apply().await;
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

impl Daemon {
    /// The setup `status` tells now.
    fn setup(&self) -> SetupStatus {
        self.applies.setup().expect("the loop looked at the setup")
    }
}

fn setup_changed(setup: &SetupStatus) -> Value {
    json!({"event": "setup_changed", "setup": setup})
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
        let setup = daemon.setup();
        assert_eq!(setup.connectors, ["DP-1", "eDP-1"]);
        assert_eq!(setup.profile.as_deref(), Some(profiles.docked.as_str()));
        assert_eq!(
            daemon.events(),
            [setup_changed(&setup), applied_by_daemon(&profiles.docked)]
        );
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
        assert_eq!(daemon.events(), [setup_changed(&daemon.setup())]);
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
        let alone = daemon.setup();
        assert_eq!(alone.connectors, ["eDP-1"]);
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        // The daemon's own apply changed outputs: no `setup_changed` for that.
        assert_eq!(
            daemon.events(),
            [setup_changed(&alone), applied_by_daemon(&profiles.alone)]
        );

        let plugged = Instant::now();
        display.connect(monitor_1());
        daemon.applied(&profiles.docked).await;
        let docked = daemon.setup();
        assert_ne!(docked.fingerprint, alone.fingerprint);
        assert_eq!(docked.connectors, ["DP-1", "eDP-1"]);
        assert_eq!(docked.profile.as_deref(), Some(profiles.docked.as_str()));
        let waited = plugged.elapsed();
        assert!(
            waited >= DEBOUNCE && waited < DEBOUNCE + 2 * POLL,
            "applied {waited:?} after the plug"
        );
        assert!(shows(&display, &extended_resolved()));

        // Its own changes, then the monitor goes.
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        assert_eq!(
            daemon.events(),
            [setup_changed(&docked), applied_by_daemon(&profiles.docked)]
        );
        display.disconnect(&ConnectorName::new("DP-1"));
        daemon.applied(&profiles.alone).await;
        assert!(shows(&display, &small_panel_resolved()));
        assert_eq!(daemon.setup(), alone);
        assert_eq!(
            daemon.events(),
            [setup_changed(&alone), applied_by_daemon(&profiles.alone)]
        );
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
        let first = daemon.setup();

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
        // One `setup_changed` for the burst, none for the setups it went through.
        assert_eq!(
            daemon.events(),
            [
                setup_changed(&first),
                setup_changed(&daemon.setup()),
                applied_by_daemon(&profiles.both)
            ]
        );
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
fn while_paused_a_change_is_seen_without_hooks_and_applied_on_resume() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = panel_only();
    display.backend().apply(&small_panel_resolved()).unwrap();
    let hooks = HookRecorder::default();
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.hooks.post_apply = vec!["post".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        pause.pause(PAUSE_WAIT).await.unwrap();
        let mut daemon = Daemon::start_with(config, pause, events).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");
        let before = daemon.setup();

        display.connect(monitor_1());
        let look = daemon.look().await;
        assert!(
            matches!(look, Err(AutoApplyError::Engine(EngineError::NotStarted))),
            "{look:?}"
        );
        assert_eq!(display.applied(), [small_panel_resolved()]);
        assert!(
            hooks.calls().is_empty(),
            "no hook while paused: {:?}",
            hooks.calls()
        );
        // The change is seen all the same: in `status`, and as an event.
        let seen = daemon.setup();
        assert_ne!(seen, before);
        assert_eq!(seen.profile.as_deref(), Some(profiles.docked.as_str()));
        assert_eq!(
            daemon.events(),
            [setup_changed(&before), setup_changed(&seen)]
        );
        daemon.quiet().await;

        // Resuming looks again at what the pause held back, once.
        daemon.pause.resume().unwrap();
        daemon.applied(&profiles.docked).await;
        assert!(shows(&display, &extended_resolved()));
        let calls: Vec<_> = hooks.calls().into_iter().map(|call| call.1).collect();
        assert_eq!(calls, ["pre_apply", "post_apply"]);
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        daemon.quiet().await;
    });
}

#[test]
fn resuming_applies_nothing_when_nothing_changed_while_paused() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::Applied { .. })), "{look:?}");
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        // Something else is put on screen by hand, on the same setup, while paused.
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.backend().apply(&small_panel_resolved()).unwrap();
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        daemon.pause.resume().unwrap();
        daemon.quiet().await;
        assert_eq!(
            display.applied(),
            [extended_resolved(), small_panel_resolved()]
        );
    });
}

#[test]
fn a_client_apply_runs_its_hooks_while_paused() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();
    let hooks = HookRecorder::default();
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.hooks.post_apply = vec!["post".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        pause.pause(PAUSE_WAIT).await.unwrap();
        let mut daemon = Daemon::start_with(config, pause, events).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");
        let params = ApplyParams {
            target: Target::Layout {
                layout: small_panel(),
            },
            save: false,
        };
        let response = daemon.applies.apply(1, params).await;
        assert!(
            matches!(response, crate::protocol::Response::Ok { .. }),
            "{response:?}"
        );
        assert!(shows(&display, &small_panel_resolved()));
        let calls: Vec<_> = hooks.calls().into_iter().map(|call| call.1).collect();
        assert_eq!(calls, ["pre_apply", "post_apply"]);
    });
}

/// Starts on the panel alone with its profile shown, then pauses: the look at start
/// settled the setup the user pauses on.
async fn paused_on_the_panel(dir: &TempDir, display: &FakeDisplay) -> Daemon {
    display.backend().apply(&small_panel_resolved()).unwrap();
    let mut daemon = Daemon::start(display_config(dir.path(), display)).await;
    let look = daemon.look().await;
    assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");
    daemon.pause.pause(PAUSE_WAIT).await.unwrap();
    daemon
}

async fn refused(daemon: &mut Daemon) {
    let look = daemon.look().await;
    assert!(
        matches!(look, Err(AutoApplyError::Engine(EngineError::NotStarted))),
        "{look:?}"
    );
}

#[test]
fn a_layout_the_user_applied_while_paused_is_kept_on_resume() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        refused(&mut daemon).await;
        // The user makes the new setup their own: the held-back look is forgotten.
        daemon.client_apply(mirrored()).await;
        daemon.no_apply().await;
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied().last(), Some(&mirrored_resolved()));
        assert!(shows(&display, &mirrored_resolved()));
    });
}

#[test]
fn a_layout_made_by_hand_after_a_change_and_back_is_kept_on_resume() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        refused(&mut daemon).await;
        // Back to the panel alone, whose profile is still shown: nothing is owed.
        display.disconnect(&ConnectorName::new("DP-1"));
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");
        // A layout of the user's own, by hand (`xrandr`), not through the daemon.
        display.backend().apply(&full_panel_resolved()).unwrap();
        daemon.no_apply().await;
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert!(shows(&display, &full_panel_resolved()));
    });
}

#[test]
fn a_change_made_outside_the_daemon_between_plug_and_unplug_is_kept_on_resume() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        refused(&mut daemon).await;
        // By hand (`xrandr`), while the other monitor is there.
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.no_apply().await;
        display.disconnect(&ConnectorName::new("DP-1"));
        // Back on the setup paused on, which does not show its profile's layout.
        refused(&mut daemon).await;
        assert!(!shows(&display, &small_panel_resolved()));
        let on_screen = display.applied();
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied(), on_screen);
        assert!(!shows(&display, &small_panel_resolved()));
    });
}

#[test]
fn a_trial_confirmed_while_paused_is_kept_on_resume() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        refused(&mut daemon).await;
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.no_apply().await;
        // A trial of what is on screen changes no output, so no look follows that could
        // settle the setup: only the confirmation can.
        let params = TrialApplyParams {
            target: Target::Layout { layout: mirrored() },
            timeout_secs: 15,
            expect: None,
        };
        for response in [
            daemon.applies.trial_apply(1, params).await,
            daemon.applies.confirm(2).await,
        ] {
            assert!(
                matches!(response, crate::protocol::Response::Ok { .. }),
                "{response:?}"
            );
        }
        daemon.no_apply().await;
        // Then by hand, on the same setup: the confirmed trial still stands for it.
        display.backend().apply(&extended_resolved()).unwrap();
        daemon.no_apply().await;
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert!(shows(&display, &extended_resolved()));
    });
}

/// The daemon is paused by `pause` before it first looks, on a panel that does not show its
/// profile's layout: resuming applies the profile, as a start would.
async fn resumed_without_a_setup_paused_on(
    config: DisplayConfig,
    pause: PauseState,
    events: Events,
    profile: &str,
) {
    let mut daemon = Daemon::start_with(config, pause, events).await;
    refused(&mut daemon).await;
    daemon.no_apply().await;
    daemon.pause.resume().unwrap();
    daemon.applied(profile).await;
}

#[test]
fn a_pause_before_the_first_look_owes_the_profile_on_resume() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = panel_only();
    display.backend().apply(&full_panel_resolved()).unwrap();
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        pause.pause(PAUSE_WAIT).await.unwrap();
        let config = display_config(dir.path(), &display);
        resumed_without_a_setup_paused_on(config, pause, events, &profiles.alone).await;
        assert!(shows(&display, &small_panel_resolved()));
    });
}

#[test]
fn a_pause_file_with_the_time_alone_owes_the_profile_on_resume() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = panel_only();
    display.backend().apply(&full_panel_resolved()).unwrap();
    let file = dir.path().join("crabrandr.paused");
    std::fs::write(&file, "1700000000\n").unwrap();
    in_virtual_time(async {
        let (pause, events) = pause_in(&file);
        assert!(pause.is_paused());
        let config = display_config(dir.path(), &display);
        resumed_without_a_setup_paused_on(config, pause, events, &profiles.alone).await;
        assert!(shows(&display, &small_panel_resolved()));
    });
}

#[test]
fn a_change_after_the_users_own_apply_while_paused_is_applied_on_resume() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        refused(&mut daemon).await;
        daemon.client_apply(mirrored()).await;
        daemon.no_apply().await;
        // The setup changes again: the user's layout was for the setup before.
        display.connect(monitor_2());
        refused(&mut daemon).await;
        daemon.no_apply().await;
        daemon.pause.resume().unwrap();
        daemon.applied(&profiles.both).await;
        assert!(shows(&display, &three_resolved()));
        daemon.no_apply().await;
    });
}

#[test]
fn a_setup_with_nothing_to_apply_does_not_replace_the_one_paused_on() {
    let dir = TempDir::new();
    save_profile(&dir, &panel_only(), small_panel());
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::Unknown { .. })), "{look:?}");
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.no_apply().await;
        display.disconnect(&ConnectorName::new("DP-1"));
        refused(&mut daemon).await;
        let on_screen = display.applied();
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied(), on_screen);
    });
}

#[test]
fn a_setup_shown_already_does_not_replace_the_one_paused_on() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        display.backend().apply(&extended_resolved()).unwrap();
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");
        display.disconnect(&ConnectorName::new("DP-1"));
        refused(&mut daemon).await;
        let on_screen = display.applied();
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied(), on_screen);
    });
}

#[test]
fn the_users_apply_does_not_replace_the_setup_paused_on() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        refused(&mut daemon).await;
        daemon.client_apply(mirrored()).await;
        daemon.no_apply().await;
        display.disconnect(&ConnectorName::new("DP-1"));
        refused(&mut daemon).await;
        let on_screen = display.applied();
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied(), on_screen);
    });
}

#[test]
fn a_restart_keeps_the_setup_paused_on_while_an_apply_is_owed() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = panel_only();
    display.backend().apply(&small_panel_resolved()).unwrap();
    let file = dir.path().join("crabrandr.paused");
    in_virtual_time(async {
        let (pause, events) = pause_in(&file);
        let mut daemon =
            Daemon::start_with(display_config(dir.path(), &display), pause, events).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.connect(monitor_1());
        refused(&mut daemon).await;
        daemon.stop();

        // Restarted on the other setup, where the apply is owed still, then back.
        let (pause, events) = pause_in(&file);
        let mut daemon =
            Daemon::start_with(display_config(dir.path(), &display), pause, events).await;
        refused(&mut daemon).await;
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.no_apply().await;
        display.disconnect(&ConnectorName::new("DP-1"));
        refused(&mut daemon).await;
        let on_screen = display.applied();
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied(), on_screen);
    });
}

/// The panel is paused on, the other monitor plugged in, a layout made by hand and the
/// monitor unplugged; `resume` comes `after` that, within `debounce_ms`.
fn resume_soon_after_the_return(after: Duration) {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        refused(&mut daemon).await;
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.no_apply().await;
        display.disconnect(&ConnectorName::new("DP-1"));
        // Even a sleep of no time yields, and the idle runtime then moves its virtual time
        // on until the loop has heard the return: with no sleep, `resume` comes first.
        if !after.is_zero() {
            tokio::time::sleep(after).await;
        }
        let on_screen = display.applied();
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied(), on_screen);
    });
}

#[test]
fn a_resume_before_the_return_has_settled_applies_nothing() {
    resume_soon_after_the_return(DEBOUNCE / 5);
}

#[test]
fn a_resume_before_the_return_is_heard_applies_nothing() {
    resume_soon_after_the_return(Duration::ZERO);
}

#[test]
fn a_resume_before_an_unowed_return_has_settled_applies_nothing() {
    let dir = TempDir::new();
    save_profile(&dir, &panel_only(), small_panel());
    let display = panel_only();
    in_virtual_time(async {
        let mut daemon = paused_on_the_panel(&dir, &display).await;
        display.connect(monitor_1());
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::Unknown { .. })), "{look:?}");
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.no_apply().await;
        display.disconnect(&ConnectorName::new("DP-1"));
        tokio::time::sleep(DEBOUNCE / 5).await;
        let on_screen = display.applied();
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert_eq!(display.applied(), on_screen);
    });
}

/// A pause state kept in `file`, with the events it publishes on.
fn pause_in(file: &std::path::Path) -> (PauseState, Events) {
    let events = Events::default();
    (
        PauseState::new(events.clone(), Some(file.to_owned())),
        events,
    )
}

/// Runs a daemon on the panel alone with its profile shown and pauses it. Then `DP-1` is
/// plugged in, and the user applies a layout of their own on that setup. Stops the daemon
/// and returns the pause file.
async fn paused_with_own_layout_then_stopped(
    dir: &TempDir,
    display: &FakeDisplay,
) -> std::path::PathBuf {
    let file = dir.path().join("crabrandr.paused");
    display.backend().apply(&small_panel_resolved()).unwrap();
    let (pause, events) = pause_in(&file);
    let mut daemon = Daemon::start_with(display_config(dir.path(), display), pause, events).await;
    let look = daemon.look().await;
    assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");
    daemon.pause.pause(PAUSE_WAIT).await.unwrap();
    display.connect(monitor_1());
    refused(&mut daemon).await;
    daemon.client_apply(mirrored()).await;
    daemon.no_apply().await;
    // The file keeps the setup the user settled on.
    let kept = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        kept.lines().nth(2),
        Some(daemon.setup().fingerprint.as_str())
    );
    daemon.stop();
    file
}

#[test]
fn a_restart_while_paused_with_a_layout_made_by_hand_and_no_change_applies_nothing() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();
    let file = dir.path().join("crabrandr.paused");
    in_virtual_time(async {
        let (pause, events) = pause_in(&file);
        let mut daemon =
            Daemon::start_with(display_config(dir.path(), &display), pause, events).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        // By hand (`xrandr`), on the same setup.
        display.backend().apply(&mirrored_resolved()).unwrap();
        daemon.no_apply().await;
        daemon.stop();

        // Restarted while paused: the setup is the one paused on, so nothing is owed.
        let (pause, events) = pause_in(&file);
        let mut daemon =
            Daemon::start_with(display_config(dir.path(), &display), pause, events).await;
        refused(&mut daemon).await;
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert!(shows(&display, &mirrored_resolved()));
    });
}

#[test]
fn a_restart_while_paused_does_not_apply_over_the_users_layout_on_resume() {
    let dir = TempDir::new();
    save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let file = paused_with_own_layout_then_stopped(&dir, &display).await;
        // Restarted, still paused, on the same setup: the look at start is refused, and
        // owed nothing, as the setup is the one the file keeps.
        let (pause, events) = pause_in(&file);
        assert!(pause.is_paused());
        let mut daemon =
            Daemon::start_with(display_config(dir.path(), &display), pause, events).await;
        refused(&mut daemon).await;
        daemon.pause.resume().unwrap();
        daemon.no_apply().await;
        assert!(shows(&display, &mirrored_resolved()));
    });
}

#[test]
fn a_restart_while_paused_after_a_setup_change_applies_on_resume() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = panel_only();
    in_virtual_time(async {
        let file = paused_with_own_layout_then_stopped(&dir, &display).await;
        // The setup changes while no daemon runs.
        display.connect(monitor_2());
        let (pause, events) = pause_in(&file);
        let mut daemon =
            Daemon::start_with(display_config(dir.path(), &display), pause, events).await;
        refused(&mut daemon).await;
        daemon.no_apply().await;
        daemon.pause.resume().unwrap();
        daemon.applied(&profiles.both).await;
        assert!(shows(&display, &three_resolved()));
    });
}

/// Pauses the daemon from inside the `pre_apply` hook, as a user who runs `crabrandr pause`
/// while the hook runs. It does not wait for permits: virtual time stands still while the
/// hook runs, so a permit held over the hook would make that wait endless.
/// Only the first hook pauses.
struct PauseInHook(PauseState, AtomicBool);

impl ProcessRunner for PauseInHook {
    fn run(&self, _spec: &CommandSpec, _timeout: Duration) -> std::io::Result<ProcessResult> {
        if self.1.swap(true, SeqCst) {
            return Ok(exited());
        }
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
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        let mut config = display_config(dir.path(), &display);
        config.hooks.pre_apply = vec!["pre".to_owned()];
        config.runner = Box::new(PauseInHook(pause.clone(), AtomicBool::new(false)));
        let mut daemon = Daemon::start_with(config, pause, events).await;
        let look = daemon.look().await;
        assert!(
            matches!(look, Err(AutoApplyError::Engine(EngineError::NotStarted))),
            "{look:?}"
        );
        assert!(display.applied().is_empty());
        assert!(daemon.pause.is_paused());
        daemon.quiet().await;
        // The apply the pause stopped is not lost: resuming makes it.
        daemon.pause.resume().unwrap();
        daemon.applied(&profiles.docked).await;
        assert!(shows(&display, &extended_resolved()));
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
            expect: None,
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
                setup_changed(&daemon.setup()),
                applied_by_daemon(&profiles.both),
            ]
        );
        assert!(shows(&display, &three_resolved()));
    });
}

#[test]
fn a_change_settled_during_a_reverted_trial_is_applied_by_pause_then_resume() {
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
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        display.connect(monitor_2());
        daemon.quiet().await;

        // In force before the look that waits for the revert, so that look is held.
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        daemon.applies.revert(2).await;
        let look = daemon.look().await;
        assert!(
            matches!(look, Err(AutoApplyError::Engine(EngineError::NotStarted))),
            "{look:?}"
        );
        // The revert's own changes settle: nothing is applied while paused.
        daemon.no_apply().await;
        assert_eq!(display.applied().len(), 3, "the test's, trial and revert");
        assert!(!shows(&display, &three_resolved()));

        daemon.pause.resume().unwrap();
        daemon.applied(&profiles.both).await;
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

/// Records every hook and puts another monitor on `DP-1` in the first `pre_apply` hook:
/// X11 reports that as a changed output only.
#[derive(Clone)]
struct SwapOnce {
    display: FakeDisplay,
    done: Arc<AtomicBool>,
}

impl ProcessRunner for SwapOnce {
    fn run(&self, spec: &CommandSpec, _timeout: Duration) -> std::io::Result<ProcessResult> {
        if spec.env["CRABRANDR_HOOK"] == "pre_apply" && !self.done.swap(true, SeqCst) {
            self.display.swap_edid(&ConnectorName::new("DP-1"), edid(3));
        }
        Ok(exited())
    }
}

#[test]
fn a_monitor_swapped_on_its_connector_during_the_hooks_gets_its_own_profile() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let swapped_setup = FakeDisplay::new([
        panel(),
        output("DP-1", Some(edid(3)), OutputConfig::Disabled),
    ]);
    let swapped_monitor = identify(
        &ConnectorName::new("DP-1"),
        Some(&edid(3)),
        Some(&mode(1920, 1080)),
        false,
    )
    .id;
    let swapped_layout = Layout {
        outputs: [
            (MonitorId::Internal, enabled(0, false)),
            (swapped_monitor, enabled(1920, true)),
        ]
        .into(),
    };
    let swapped = save_profile(&dir, &swapped_setup, swapped_layout);
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.runner = Box::new(SwapOnce {
        display: display.clone(),
        done: Arc::default(),
    });
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        let look = daemon.look().await;
        assert!(
            matches!(&look, Ok(Matched::SetupChanged { profile }) if *profile == profiles.docked),
            "{look:?}"
        );
        daemon.applied(&swapped).await;
        assert!(shows(&display, &extended_resolved()));
        assert_eq!(daemon.setup().profile.as_deref(), Some(swapped.as_str()));
    });
}

#[test]
fn a_look_that_cannot_read_the_profiles_sends_no_apply_failed() {
    let dir = TempDir::new();
    let display = laptop_only();
    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    std::fs::write(
        dir.path().join("config").join("profiles"),
        "not a directory",
    )
    .unwrap();
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        let look = daemon.look().await;
        assert!(
            matches!(look, Err(AutoApplyError::Engine(EngineError::Source(_)))),
            "{look:?}"
        );
        // The setup is seen all the same; no profile is known for it.
        let setup = daemon.setup();
        assert_eq!(setup.profile, None);
        assert_eq!(daemon.events(), [setup_changed(&setup)]);
        assert!(display.applied().is_empty());
    });
}

#[test]
fn a_failed_apply_sends_apply_failed() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = laptop_only();
    display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        let look = daemon.look().await;
        assert!(look.is_err(), "{look:?}");
        let events = daemon.events();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0], setup_changed(&daemon.setup()));
        assert_eq!(events[1]["event"], "apply_failed");
        // Not tried again until the next setup change.
        daemon.quiet().await;
        display.disconnect(&ConnectorName::new("DP-1"));
        daemon.applied(&profiles.alone).await;
    });
}

#[test]
fn a_loop_dropped_from_the_event_hub_listens_again_and_looks() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let display = panel_only();
    display.backend().apply(&small_panel_resolved()).unwrap();
    in_virtual_time(async {
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        let mut daemon =
            Daemon::start_with(display_config(dir.path(), &display), pause, events.clone()).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        display.connect(monitor_1());
        let look = daemon.look().await;
        assert!(
            matches!(look, Err(AutoApplyError::Engine(EngineError::NotStarted))),
            "{look:?}"
        );
        // More events than any queue holds, without yielding: the loop falls behind and
        // is dropped from the hub (and so is the test's listener).
        for _ in 0..300 {
            events.publish(&crate::protocol::Event::Paused);
        }
        assert_eq!(events.subscribers(), 0);
        // It listens again and looks once.
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::SameSetup)), "{look:?}");
        assert_eq!(events.subscribers(), 1);
        // It hears the resume, so the change the pause held back is applied.
        daemon.pause.resume().unwrap();
        daemon.applied(&profiles.docked).await;
    });
}

// --- Several profiles for one setup (R-PROF-9) -------------------------------------------

#[test]
fn the_chosen_profile_is_told_and_applied_at_the_next_plug_and_at_start() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    // A second profile for the docked setup, sorted after the generated name. It holds the
    // layout on screen at first, so applying it changes no output and no look follows.
    let store = crabrandr_core::store::ProfileStore::new(dir.path().join("config"));
    store
        .profiles()
        .duplicate(&profiles.docked, "zulu")
        .unwrap();
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();

    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        let look = daemon.look().await;
        assert!(matches!(look, Ok(Matched::AlreadyShown { .. })), "{look:?}");

        let params = ApplyParams {
            target: Target::Profile {
                name: "zulu".to_owned(),
            },
            save: true,
        };
        daemon.applies.apply(1, params).await;
        assert_eq!(daemon.setup().profile.as_deref(), Some("zulu"));
        daemon.no_apply().await;

        // The next plug. The two layouts differ from here on, to tell which was applied.
        let mut zulu = store.profiles().load("zulu").unwrap();
        zulu.value.layout = mirrored();
        store.profiles().save(&mut zulu).unwrap();
        daemon.events();
        display.disconnect(&ConnectorName::new("DP-1"));
        daemon.applied(&profiles.alone).await;
        daemon.no_apply().await;
        daemon.events();
        display.connect(monitor_1());
        daemon.applied("zulu").await;
        assert!(shows(&display, &mirrored_resolved()));
        let setup = daemon.setup();
        assert_eq!(setup.profile.as_deref(), Some("zulu"));
        assert_eq!(
            daemon.events(),
            [setup_changed(&setup), applied_by_daemon("zulu")]
        );
        daemon.stop();

        // Daemon start.
        display.backend().apply(&extended_resolved()).unwrap();
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.applied("zulu").await;
    });
}

#[test]
fn a_confirmed_trial_of_a_profile_is_told_at_once() {
    let dir = TempDir::new();
    let profiles = save_profiles(&dir);
    let store = crabrandr_core::store::ProfileStore::new(dir.path().join("config"));
    store
        .profiles()
        .duplicate(&profiles.docked, "zulu")
        .unwrap();
    let display = laptop_only();
    display.backend().apply(&extended_resolved()).unwrap();

    in_virtual_time(async {
        let mut daemon = Daemon::start(display_config(dir.path(), &display)).await;
        daemon.look().await.unwrap();
        // The layout on screen already, so no output changes and no look follows.
        let params = TrialApplyParams {
            target: Target::Profile {
                name: "zulu".to_owned(),
            },
            timeout_secs: 15,
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        assert_eq!(
            daemon.setup().profile.as_deref(),
            Some(profiles.docked.as_str())
        );
        daemon.applies.confirm(2).await;
        assert_eq!(daemon.setup().profile.as_deref(), Some("zulu"));
        daemon.stop();
    });
}
