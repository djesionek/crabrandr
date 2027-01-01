//! The window manager task with the apply path and the match-and-apply loop, on the fake
//! display and a fake window manager, in virtual time.

use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

use crabrandr_core::{
    backend::{
        ApplyStep, DisplayBackend,
        fake::{FakeDisplay, Step},
    },
    config::RestoreConfig,
    lid::{LidReading, LidState},
    model::{ConnectorName, Layout, MonitorId, Output, ResolvedLayout},
    recovery,
    store::ProfileStore,
    wm::{
        CommandOutcome, ContainerId, Unused, Window, WindowId, WmCommand, WmOutput, WmState,
        WmSubscription, WorkspaceState, X11WindowId,
        fake::{Call, FakeWm},
        persist::SnapshotStore,
    },
};
use tokio::time::Instant;

use super::*;
use crate::{
    daemon::{LidChanges, MatchConfig, MatchLoop, PauseState},
    engine::{ApplyRequest, Engine, LayoutSource, SaveResult, Settings, SystemClock},
    protocol::{ApplyParams, Response, Target, TrialApplyParams},
    testutil::{
        TempDir, display_config, extended, extended_resolved, external_monitor, laptop_only,
        laptop_resolved,
    },
};

const DEBOUNCE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(10);
/// A wait long enough for anything due to have happened.
const QUIET: Duration = Duration::from_secs(10);
const PANEL: &str = "eDP-1";
const DOCK: &str = "DP-1";

fn in_virtual_time<F: Future>(scenario: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(3600), scenario)
            .await
            .expect("the scenario hung")
    })
}

// --- The fake window manager --------------------------------------------------------------

/// What happens at the window manager when the daemon executes a command.
type OnExecute = Box<dyn FnMut(&WmCommand) + Send>;

/// The [`FakeWm`], made to carry out the moves it is told, and to hold events back until
/// the next barrier.
#[derive(Clone, Default)]
struct Wm {
    fake: FakeWm,
    shared: Arc<Mutex<Shared>>,
}

#[derive(Default)]
struct Shared {
    state: WmState,
    held: Vec<WmEvent>,
    /// How often the outputs were read.
    reads: usize,
    executed: Vec<(Instant, WmCommand)>,
    /// What the window manager shows once the first command has run.
    appears: Option<WmState>,
    /// Closes with the next move of a workspace, which covers it.
    covered: Option<String>,
    on_execute: Option<OnExecute>,
    /// What changes right after the next state read, before its barrier.
    after_state: Option<WmState>,
}

impl Wm {
    fn show(&self, outputs: &[(&str, bool)], state: WmState) {
        self.fake.set_outputs(
            outputs
                .iter()
                .map(|(name, active)| WmOutput {
                    name: ConnectorName::new(*name),
                    active: *active,
                })
                .collect(),
        );
        self.fake.set_state(state.clone());
        self.shared.lock().unwrap().state = state;
    }

    fn emit(&self, event: WmEvent) {
        self.fake.emit(Ok(event));
    }

    /// Delivers `event` only right before the next barrier: the window manager sent it,
    /// and it is still on its way.
    fn hold(&self, event: WmEvent) {
        self.shared.lock().unwrap().held.push(event);
    }

    fn commands(&self) -> Vec<WmCommand> {
        let shared = self.shared.lock().unwrap();
        shared.executed.iter().map(|(_, c)| c.clone()).collect()
    }

    fn connector(&self) -> ConnectWm {
        self.fake.set_process(Some(1));
        let wm = self.clone();
        Box::new(move || Ok(Box::new(wm.clone()) as super::Wm))
    }
}

impl WmIntegration for Wm {
    fn outputs(&mut self) -> Result<Vec<WmOutput>, WmError> {
        let reads = {
            let mut shared = self.shared.lock().unwrap();
            shared.reads += 1;
            shared.reads
        };
        // A task that spins keeps virtual time from advancing: fail it, do not hang.
        assert!(reads < 1000, "the window manager task spins");
        self.fake.outputs()
    }

    fn state(&mut self) -> Result<WmState, WmError> {
        let answer = self.fake.state();
        let mut shared = self.shared.lock().unwrap();
        if let Some(next) = shared.after_state.take() {
            shared.state = next.clone();
            self.fake.set_state(next);
            self.fake.emit(Ok(WmEvent::WorkspacesChanged));
        }
        answer
    }

    fn execute(&mut self, commands: &[WmCommand]) -> Result<Vec<CommandOutcome>, WmError> {
        let outcomes = self.fake.execute(commands)?;
        let mut shared = self.shared.lock().unwrap();
        for command in commands {
            shared.executed.push((Instant::now(), command.clone()));
            match command {
                WmCommand::MoveWorkspaceToOutput { workspace, output } => {
                    for w in &mut shared.state.workspaces {
                        if w.name == *workspace {
                            w.output = output.clone();
                            w.visible = true;
                        }
                    }
                    if let Some(covered) = shared.covered.take() {
                        shared.state.workspaces.retain(|w| w.name != covered);
                    }
                }
                WmCommand::MoveWindowToWorkspace { window, workspace } => {
                    for w in &mut shared.state.windows {
                        if w.id.container == *window {
                            w.workspace.clone_from(workspace);
                        }
                    }
                }
                _ => {}
            }
            if let Some(state) = shared.appears.take() {
                shared.state = state;
            }
            if let Some(hook) = &mut shared.on_execute {
                hook(command);
            }
        }
        self.fake.set_state(shared.state.clone());
        Ok(outcomes)
    }

    fn barrier(&mut self) -> Result<u64, WmError> {
        for event in std::mem::take(&mut self.shared.lock().unwrap().held) {
            self.fake.emit(Ok(event));
        }
        self.fake.barrier()
    }

    fn process(&mut self) -> Result<Option<WmProcess>, WmError> {
        self.fake.process()
    }

    fn age(&mut self) -> Result<Option<Duration>, WmError> {
        self.fake.age()
    }

    fn assigned_workspaces(&mut self) -> Result<Vec<String>, WmError> {
        self.fake.assigned_workspaces()
    }

    fn made_up_workspaces(&mut self, outputs: usize) -> Result<Vec<String>, WmError> {
        self.fake.made_up_workspaces(outputs)
    }

    fn watch_unused(&mut self, names: &[String]) {
        self.fake.watch_unused(names);
    }

    fn unused(&mut self) -> Unused {
        self.fake.unused()
    }

    fn subscribe(&self) -> Result<WmSubscription, WmError> {
        self.fake.subscribe()
    }
}

fn workspace(name: &str, output: &str, visible: bool, focused: bool) -> WorkspaceState {
    WorkspaceState {
        name: name.to_owned(),
        output: ConnectorName::new(output),
        visible,
        focused,
    }
}

fn window(workspace: &str) -> Window {
    Window {
        id: WindowId {
            container: ContainerId::new(7),
            x11: X11WindowId::new(0x40_0007),
        },
        class: Some("Firefox".to_owned()),
        instance: None,
        workspace: workspace.to_owned(),
    }
}

/// Docked: `1` on the panel, `2` with a window shown and focused on the monitor.
fn docked_state() -> WmState {
    WmState {
        workspaces: vec![
            workspace("1", PANEL, true, false),
            workspace("2", DOCK, true, true),
        ],
        windows: vec![window("2")],
    }
}

/// Both workspaces on the panel, as i3 leaves them when the monitor goes.
fn evacuated_state() -> WmState {
    WmState {
        workspaces: vec![
            workspace("1", PANEL, true, true),
            workspace("2", PANEL, false, false),
        ],
        windows: vec![window("2")],
    }
}

/// Evacuated, but with a new workspace `3` on the monitor that came back.
fn flickered_state() -> WmState {
    let mut state = evacuated_state();
    state.workspaces.push(workspace("3", DOCK, true, false));
    state
}

const DOCKED: [(&str, bool); 2] = [(PANEL, true), (DOCK, true)];
const UNDOCKED: [(&str, bool); 2] = [(PANEL, true), (DOCK, false)];

// --- The daemon under test ----------------------------------------------------------------

fn save_profile(dir: &TempDir, display: &FakeDisplay, layout: Layout) -> String {
    save_profile_with(dir, display, layout, LidState::Open)
}

fn save_profile_with(
    dir: &TempDir,
    display: &FakeDisplay,
    layout: Layout,
    lid: LidState,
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
        lid: Some(LidReading::Lid(lid)),
        expect: None,
    };
    match engine
        .apply(&mut display.backend(), &request)
        .unwrap()
        .saved
    {
        SaveResult::Created(name) => name,
        other => panic!("not saved: {other:?}"),
    }
}

/// The panel alone, as [`laptop_only`] shows it, for a setup without the monitor.
fn panel_alone() -> Layout {
    let mut layout = extended();
    layout.outputs.retain(|id, _| *id == MonitorId::Internal);
    layout
}

struct Daemon {
    applies: Applies,
    display: FakeDisplay,
    dir: TempDir,
    docked: String,
    /// The profile of the docked setup with the lid closed; its layout is the docked one.
    closed: String,
    lid_closed: Arc<AtomicBool>,
    pause: PauseState,
}

impl Daemon {
    /// A docked laptop with profiles for docked and alone, and the daemon's tasks.
    async fn start(wm: ConnectWm) -> Self {
        Self::start_watching(wm, None).await
    }

    async fn start_watching(wm: ConnectWm, changes: Option<LidChanges>) -> Self {
        Self::start_with(wm, changes, true).await
    }

    async fn start_with(wm: ConnectWm, changes: Option<LidChanges>, workspaces: bool) -> Self {
        let dir = TempDir::new();
        let display = laptop_only();
        let alone = laptop_only();
        alone.remove(&ConnectorName::new(DOCK));
        save_profile(&dir, &alone, panel_alone());
        let docked = save_profile(&dir, &laptop_only(), extended());
        let closed = save_profile_with(&dir, &laptop_only(), extended(), LidState::Closed);
        let events = Events::default();
        let lid_closed = Arc::new(AtomicBool::new(false));
        let mut config = display_config(dir.path(), &display);
        let lid = lid_closed.clone();
        config.lid = Box::new(move || {
            Some(LidReading::Lid(if lid.load(SeqCst) {
                LidState::Closed
            } else {
                LidState::Open
            }))
        });
        let pause = PauseState::in_memory(events.clone());
        let applies = Applies::start(config, events.clone(), pause.clone()).await;
        let matching = MatchConfig {
            debounce: DEBOUNCE,
            lid: changes,
            chooser: None,
        };
        let (looks, _) = mpsc::unbounded_channel();
        tokio::spawn(
            MatchLoop::new(applies.clone(), events.clone(), matching)
                .observed(Intake::Poll(POLL), looks)
                .run(),
        );
        let config = WmConfig {
            connect: wm,
            state_dir: dir.path().join("state"),
            session_file: Some(dir.path().join("wm.session")),
            restore: RestoreConfig {
                workspaces,
                windows: true,
                focus: true,
            },
            settle: DEBOUNCE,
        };
        tokio::spawn(
            WmLoop::new(applies.clone(), events, config)
                .polling(POLL)
                .run(),
        );
        Self {
            applies,
            display,
            dir,
            docked,
            closed,
            lid_closed,
            pause,
        }
    }

    fn shows(&self, layout: &ResolvedLayout) -> bool {
        recovery::shows(&self.display.backend().query().unwrap(), layout)
    }

    /// Makes a second profile of the docked setup, with the docked layout, the preferred
    /// one, without any apply.
    fn prefer_another(&self) -> String {
        let store = ProfileStore::new(self.dir.path().join("config"));
        let mut profile = store.profiles().load(&self.docked).unwrap().value;
        profile.name = "zz-other".to_owned();
        let fingerprint = profile.fingerprint.clone();
        store.profiles().create(profile).unwrap();
        store.choose(&fingerprint, "zz-other").unwrap();
        "zz-other".to_owned()
    }

    async fn apply_extended(&self) {
        let params = ApplyParams {
            target: Target::Layout { layout: extended() },
            save: false,
        };
        let response = self.applies.apply(1, params).await;
        assert!(matches!(response, Response::Ok { .. }), "{response:?}");
    }

    /// The monitor the docked profile's snapshot has workspace `name` on.
    fn recorded(&self, name: &str) -> Option<MonitorId> {
        self.recorded_for(&self.docked, name)
    }

    fn recorded_for(&self, profile: &str, name: &str) -> Option<MonitorId> {
        let stored = SnapshotStore::new(self.dir.path().join("state"))
            .load(profile)
            .unwrap()?;
        stored
            .snapshot
            .workspaces
            .iter()
            .find(|w| w.name == name)
            .map(|w| w.monitor.clone())
    }
}

/// Events that change nothing of what is recorded are read, and lead to no write.
#[test]
fn a_snapshot_that_did_not_change_is_not_written_again() {
    use std::os::unix::fs::MetadataExt;
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        let path = daemon
            .dir
            .path()
            .join("state/snapshots")
            .join(format!("{}.toml", daemon.docked));
        // Every write puts a new file in place of the old one.
        let written = || {
            let file = std::fs::metadata(&path).unwrap();
            (file.ino(), file.mtime(), file.mtime_nsec())
        };
        let (first, reads) = (written(), wm.shared.lock().unwrap().reads);

        for event in [WmEvent::WorkspacesChanged, WmEvent::WindowsChanged] {
            wm.emit(event);
            quiet().await;
        }
        assert_eq!(wm.shared.lock().unwrap().reads, reads + 2, "not read");
        assert_eq!(written(), first, "written though nothing changed");

        let mut moved = docked_state();
        moved.windows = vec![window("1")];
        wm.show(&DOCKED, moved);
        wm.emit(WmEvent::WindowsChanged);
        quiet().await;
        assert_ne!(written(), first, "a change is written");
    });
}

#[test]
fn an_apply_that_works_at_the_third_try_is_followed_by_one_restore() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        wm.show(&UNDOCKED, evacuated_state());
        daemon.display.disconnect(&ConnectorName::new(DOCK));
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        let before = wm.commands().len();

        // Back on a dock that is not ready, though i3 has its output: a restore between two
        // tries would find all it needs.
        let step = Step::on(ConnectorName::new(DOCK), ApplyStep::Configure);
        daemon.display.not_ready_at(step, 2);
        wm.show(&DOCKED, evacuated_state());
        daemon.display.connect(monitor(false));
        wm.emit(WmEvent::OutputsChanged);
        tokio::time::sleep(DEBOUNCE + Duration::from_secs(4)).await;
        assert_eq!(daemon.display.failed_applies(), 2);
        assert_eq!(wm.commands().len(), before, "restored between two tries");
        quiet().await;
        assert!(daemon.shows(&extended_resolved()));
        let moves = wm.commands()[before..]
            .iter()
            .filter(|command| **command == move_to_dock())
            .count();
        assert_eq!(moves, 1);
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));
    });
}

/// The monitor as it is when plugged in again, `lit` as the docked layout has it.
fn monitor(lit: bool) -> Output {
    let mut monitor = laptop_only()
        .backend()
        .query()
        .unwrap()
        .into_iter()
        .find(|output| output.connector == ConnectorName::new(DOCK))
        .unwrap();
    if lit {
        monitor.current = extended().outputs[&external_monitor()];
    }
    monitor
}

async fn quiet() {
    tokio::time::sleep(QUIET).await;
}

fn move_to_dock() -> WmCommand {
    WmCommand::MoveWorkspaceToOutput {
        workspace: "2".to_owned(),
        output: ConnectorName::new(DOCK),
    }
}

// --- Scenarios ----------------------------------------------------------------------------

#[test]
fn undock_and_redock_puts_the_workspaces_back_without_recording_the_evacuation() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        assert!(daemon.shows(&extended_resolved()));
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));
        assert_eq!(wm.commands(), []);

        // Undock: i3 evacuates before the daemon hears anything from the display.
        wm.show(&UNDOCKED, evacuated_state());
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));
        daemon.display.disconnect(&ConnectorName::new(DOCK));
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));

        // Re-dock: the layout is applied, but i3 has not taken the monitor back yet.
        // What is visible on the panel differs from the snapshot, so a restore that did not
        // wait for i3 would show.
        let mut waiting = evacuated_state();
        waiting.workspaces[0].visible = false;
        waiting.workspaces[1].visible = true;
        wm.show(&UNDOCKED, waiting);
        daemon.display.connect(monitor(false));
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        assert!(daemon.shows(&extended_resolved()));
        assert_eq!(wm.commands(), [], "restored before i3 had the outputs");

        wm.show(&DOCKED, evacuated_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));

        // Recording goes on after the restore.
        let mut state = docked_state();
        state.workspaces.push(workspace("9", DOCK, false, false));
        wm.show(&DOCKED, state);
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_eq!(daemon.recorded("9"), Some(external_monitor()));
    });
}

#[test]
fn an_output_change_still_on_its_way_keeps_the_state_read_out_of_the_snapshot() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));

        // The monitor flickered: i3's outputs match again, its workspaces do not, and its
        // output event is behind the workspace event.
        wm.show(&DOCKED, flickered_state());
        wm.hold(WmEvent::OutputsChanged);
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));
    });
}

#[test]
fn a_change_the_display_reports_stops_recording_though_nothing_is_applied() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;

        // Gone and back before the daemon looks, lit as before: nothing to apply, and no
        // output event from i3.
        wm.show(&DOCKED, flickered_state());
        daemon.display.disconnect(&ConnectorName::new(DOCK));
        daemon.display.connect(monitor(true));
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_eq!(daemon.display.applied().len(), 1, "only the apply at start");
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));
    });
}

#[test]
fn a_setup_change_without_a_display_event_restores_before_recording() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        // The closed lid's profile has `2` on the panel.
        let store = SnapshotStore::new(daemon.dir.path().join("state"));
        let mut stored = store.load(&daemon.docked).unwrap().unwrap().snapshot;
        for workspace in &mut stored.workspaces {
            workspace.monitor = MonitorId::Internal;
        }
        store
            .save(&daemon.closed, &mut StoredSnapshot::new(stored))
            .unwrap();

        daemon.lid_closed.store(true, SeqCst);
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        let expected = WmCommand::MoveWorkspaceToOutput {
            workspace: "2".to_owned(),
            output: ConnectorName::new(PANEL),
        };
        assert!(wm.commands().contains(&expected), "{:?}", wm.commands());
    });
}

#[test]
fn a_lid_change_stops_recording_until_its_profile_is_restored() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let (lid, changes) = tokio::sync::watch::channel(());
        let daemon = Daemon::start_watching(wm.connector(), Some(changes)).await;
        quiet().await;
        // The closed lid's profile has `2` on the panel.
        let store = SnapshotStore::new(daemon.dir.path().join("state"));
        let mut stored = store.load(&daemon.docked).unwrap().unwrap().snapshot;
        for workspace in &mut stored.workspaces {
            workspace.monitor = MonitorId::Internal;
        }
        store
            .save(&daemon.closed, &mut StoredSnapshot::new(stored))
            .unwrap();

        // Neither the display nor i3 says anything: the lid's signal is all there is.
        daemon.lid_closed.store(true, SeqCst);
        lid.send(()).unwrap();
        quiet().await;
        let expected = WmCommand::MoveWorkspaceToOutput {
            workspace: "2".to_owned(),
            output: ConnectorName::new(PANEL),
        };
        assert!(wm.commands().contains(&expected), "{:?}", wm.commands());
    });
}

#[test]
fn an_apply_stops_a_restore_and_another_one_follows() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;

        let link = daemon.applies.wm().clone();
        let applied = Arc::new(AtomicUsize::new(0));
        let count = applied.clone();
        wm.shared.lock().unwrap().on_execute = Some(Box::new(move |_| {
            if count.fetch_add(1, SeqCst) == 0 {
                link.setup_changed();
            }
        }));
        wm.show(&DOCKED, flickered_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        let executed = wm.shared.lock().unwrap().executed.clone();
        assert!(executed.len() > 1, "{executed:?}");
        assert!(
            executed[1].0 - executed[0].0 >= DEBOUNCE,
            "the restore went on: {executed:?}"
        );
    });
}

#[test]
fn nothing_is_restored_during_a_trial_that_is_then_reverted() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;

        // The trial turns both monitors the other way round: same outputs.
        let mut layout = extended();
        for config in layout.outputs.values_mut() {
            if let crabrandr_core::model::OutputConfig::Enabled(settings) = config {
                settings.position.x = 1920 - settings.position.x;
            }
        }
        let params = TrialApplyParams {
            target: Target::Layout { layout },
            timeout_secs: 30,
            expect: None,
        };
        let response = daemon.applies.trial_apply(1, params).await;
        assert!(matches!(response, Response::Ok { .. }), "{response:?}");
        wm.show(&DOCKED, flickered_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        assert!(daemon.applies.trial_running());
        assert_eq!(wm.commands(), [], "restored during the trial");

        let response = daemon.applies.revert(2).await;
        assert!(matches!(response, Response::Ok { .. }), "{response:?}");
        quiet().await;
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
    });
}

#[test]
fn a_client_apply_is_followed_by_a_restore() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;

        // No event of the window manager: the apply alone suspends and restores.
        wm.show(&DOCKED, flickered_state());
        let params = ApplyParams {
            target: Target::Layout { layout: extended() },
            save: false,
        };
        let response = daemon.applies.apply(1, params).await;
        assert!(matches!(response, Response::Ok { .. }), "{response:?}");
        quiet().await;
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
    });
}

#[test]
fn a_connection_lost_while_reading_is_opened_again_and_restored() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;

        wm.show(&DOCKED, flickered_state());
        wm.fake
            .fail_next(Call::State, WmError::Connection("gone".to_owned()));
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));
    });
}

// --- A window manager restart -------------------------------------------------------------

/// What i3 shows after an in-place restart, with `window` moved to `workspace` since the
/// last record: the X11 window id is the same, the container id is new.
fn restarted_state(mut state: WmState, workspace: &str) -> WmState {
    for window in &mut state.windows {
        window.id.container = ContainerId::new(99);
        window.workspace = workspace.to_owned();
    }
    state
}

/// The workspace the docked profile's snapshot has the window on.
fn recorded_window(daemon: &Daemon) -> String {
    let stored = SnapshotStore::new(daemon.dir.path().join("state"))
        .load(&daemon.docked)
        .unwrap()
        .unwrap();
    stored.snapshot.windows[0].workspace.clone()
}

/// i3 announces the restart and its subscription connects again.
fn restart(wm: &Wm) {
    wm.emit(WmEvent::Restarting);
    wm.emit(WmEvent::Resync);
}

#[test]
fn a_restart_moves_nothing_and_tracking_goes_on_also_while_paused() {
    for paused in [false, true] {
        in_virtual_time(async {
            let wm = Wm::default();
            wm.show(&DOCKED, docked_state());
            let daemon = Daemon::start(wm.connector()).await;
            quiet().await;
            if paused {
                pause(&daemon).await;
            }

            // Moved right before the restart, so not recorded yet.
            wm.show(&DOCKED, restarted_state(docked_state(), "1"));
            restart(&wm);
            quiet().await;
            assert_eq!(wm.commands(), [], "paused: {paused}");
            assert_eq!(recorded_window(&daemon), "1", "paused: {paused}");
            assert!(daemon.applies.wm().tracker().is_tracking());

            wm.show(&DOCKED, restarted_state(docked_state(), "2"));
            wm.emit(WmEvent::WindowsChanged);
            quiet().await;
            assert_eq!(recorded_window(&daemon), "2", "paused: {paused}");
        });
    }
}

#[test]
fn a_restart_that_breaks_a_read_still_moves_nothing() {
    for call in [Call::State, Call::Barrier] {
        in_virtual_time(async {
            let wm = Wm::default();
            wm.show(&DOCKED, docked_state());
            let daemon = Daemon::start(wm.connector()).await;
            quiet().await;

            wm.show(&DOCKED, restarted_state(docked_state(), "1"));
            wm.fake
                .fail_next(call, WmError::Connection("gone".to_owned()));
            wm.emit(WmEvent::WindowsChanged);
            // The announcement is behind the event that led to the failed read.
            wm.emit(WmEvent::Restarting);
            quiet().await;
            assert_eq!(wm.commands(), [], "{call:?}");
            assert_eq!(recorded_window(&daemon), "1", "{call:?}");
        });
    }
}

fn move_window_back() -> WmCommand {
    WmCommand::MoveWindowToWorkspace {
        window: ContainerId::new(99),
        workspace: "2".to_owned(),
    }
}

/// A window manager started anew within the restart's time, or one whose process cannot be
/// told, is not the one that restarted in place: what it shows is not recorded over the
/// snapshot.
#[test]
fn a_new_window_manager_process_after_a_restart_is_restored() {
    for (before, after) in [(Some(1), Some(2)), (Some(1), None), (None, None)] {
        for paused in [false, true] {
            in_virtual_time(async {
                let wm = Wm::default();
                wm.show(&DOCKED, docked_state());
                let connect = wm.connector();
                wm.fake.set_process(before);
                let daemon = Daemon::start(connect).await;
                quiet().await;
                if paused {
                    pause(&daemon).await;
                }

                wm.fake.set_process(after);
                wm.show(&DOCKED, restarted_state(docked_state(), "1"));
                restart(&wm);
                quiet().await;
                let case = format!("process: {before:?} then {after:?}, paused: {paused}");
                if paused {
                    assert_eq!(wm.commands(), [], "{case}");
                    // Nor later: it is still not what the user arranged.
                    wm.emit(WmEvent::WindowsChanged);
                    quiet().await;
                } else {
                    assert!(wm.commands().contains(&move_window_back()), "{case}");
                }
                assert_eq!(recorded_window(&daemon), "2", "{case}");
            });
        }
    }
}

#[test]
fn another_profile_preferred_over_a_restart_is_restored() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        let store = SnapshotStore::new(daemon.dir.path().join("state"));
        let mut snapshot = store.load(&daemon.docked).unwrap().unwrap();
        snapshot.snapshot.windows[0].workspace = "1".to_owned();
        let other = daemon.prefer_another();
        store.save(&other, &mut snapshot).unwrap();

        wm.show(&DOCKED, restarted_state(docked_state(), "2"));
        restart(&wm);
        quiet().await;
        assert!(
            wm.commands().contains(&WmCommand::MoveWindowToWorkspace {
                window: ContainerId::new(99),
                workspace: "1".to_owned(),
            }),
            "{:?}",
            wm.commands()
        );
    });
}

/// The name of the profile restored last may come to stand for another setup, as when
/// that setup's profile takes it over after a lid change nobody reported. A restart then
/// is not the empty restore of the arrangement restored before.
#[test]
fn the_same_profile_name_for_another_setup_is_restored_over_a_restart() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        let store = ProfileStore::new(daemon.dir.path().join("config"));
        let mut other = store.profiles().load(&daemon.closed).unwrap().value;
        other.name.clone_from(&daemon.docked);
        store.profiles().delete(&daemon.docked).unwrap();
        store.profiles().delete(&daemon.closed).unwrap();
        store.profiles().create(other).unwrap();
        assert_eq!(recorded_window(&daemon), "2", "the snapshot is kept");
        daemon.lid_closed.store(true, SeqCst);

        wm.show(&DOCKED, restarted_state(docked_state(), "1"));
        restart(&wm);
        quiet().await;

        let commands = wm.commands();
        assert!(commands.contains(&move_window_back()), "{commands:?}");
    });
}

#[test]
fn a_restart_while_a_restore_is_pending_restores_by_x11_window_id() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        wm.show(&UNDOCKED, evacuated_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;

        wm.show(&UNDOCKED, restarted_state(evacuated_state(), "1"));
        restart(&wm);
        quiet().await;
        assert_eq!(wm.commands(), []);
        assert_eq!(recorded_window(&daemon), "2");

        wm.show(&DOCKED, restarted_state(flickered_state(), "1"));
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        let commands = wm.commands();
        assert!(commands.contains(&move_to_dock()), "{commands:?}");
        assert!(
            commands.contains(&WmCommand::MoveWindowToWorkspace {
                window: ContainerId::new(99),
                workspace: "2".to_owned(),
            }),
            "{commands:?}"
        );
    });
}

#[test]
fn a_window_manager_that_comes_back_long_after_its_restart_is_restored() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let _daemon = Daemon::start(wm.connector()).await;
        quiet().await;

        wm.emit(WmEvent::Restarting);
        tokio::time::sleep(RESTART_TIME * 2).await;
        wm.show(&DOCKED, restarted_state(docked_state(), "1"));
        wm.emit(WmEvent::Resync);
        quiet().await;
        assert!(
            wm.commands().contains(&WmCommand::MoveWindowToWorkspace {
                window: ContainerId::new(99),
                workspace: "2".to_owned(),
            }),
            "{:?}",
            wm.commands()
        );
    });
}

// --- Without a window manager -------------------------------------------------------------

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn without_a_window_manager_the_daemon_applies_and_says_so_once() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = crate::testutil::capture_log(subscriber);
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let tries = Arc::new(AtomicUsize::new(0));
        let running = Arc::new(Mutex::new(false));
        let (count, up, started) = (tries.clone(), running.clone(), wm.clone());
        let connect: ConnectWm = Box::new(move || {
            count.fetch_add(1, SeqCst);
            if *up.lock().unwrap() {
                Ok(Box::new(started.clone()) as super::Wm)
            } else {
                Err(WmError::NotRunning)
            }
        });
        let daemon = Daemon::start(connect).await;
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert!(daemon.shows(&extended_resolved()));
        assert!(!daemon.shows(&laptop_resolved()));
        let tried = tries.load(SeqCst);
        assert!((3..30).contains(&tried), "{tried} tries in five minutes");
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text.matches("cannot reach the window manager").count(),
            1,
            "{text}"
        );

        // It starts later: tracking begins.
        *running.lock().unwrap() = true;
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));
    });
}

#[test]
fn a_change_right_after_a_read_is_read_again() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;

        let mut next = docked_state();
        next.workspaces.push(workspace("9", DOCK, false, false));
        wm.shared.lock().unwrap().after_state = Some(next);
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_eq!(daemon.recorded("9"), Some(external_monitor()));
    });
}

#[test]
fn the_preferred_profile_of_the_setup_is_the_active_one() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        let other = daemon.prefer_another();
        quiet().await;
        assert_eq!(daemon.recorded_for(&other, "2"), Some(external_monitor()));
        assert_eq!(daemon.recorded("2"), None);
    });
}

#[test]
fn another_profile_preferred_without_an_apply_is_restored_not_overwritten() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;

        // The other profile remembers `2` on the panel.
        let store = SnapshotStore::new(daemon.dir.path().join("state"));
        let mut snapshot = store.load(&daemon.docked).unwrap().unwrap().snapshot;
        for workspace in &mut snapshot.workspaces {
            workspace.monitor = MonitorId::Internal;
        }
        store
            .save("zz-other", &mut StoredSnapshot::new(snapshot))
            .unwrap();
        let other = daemon.prefer_another();
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        let expected = WmCommand::MoveWorkspaceToOutput {
            workspace: "2".to_owned(),
            output: ConnectorName::new(PANEL),
        };
        assert!(wm.commands().contains(&expected), "{:?}", wm.commands());
        assert_eq!(daemon.recorded_for(&other, "2"), Some(MonitorId::Internal));
    });
}

/// The daemon tracking the docked profile, and a second profile of the setup that sorts
/// after it, with `2` on the panel in its snapshot.
async fn with_a_second_profile(wm: &Wm) -> Daemon {
    wm.show(&DOCKED, docked_state());
    let daemon = Daemon::start(wm.connector()).await;
    quiet().await;
    let store = ProfileStore::new(daemon.dir.path().join("config"));
    let mut profile = store.profiles().load(&daemon.docked).unwrap().value;
    profile.name = "zz-other".to_owned();
    store.profiles().create(profile).unwrap();
    let snapshots = SnapshotStore::new(daemon.dir.path().join("state"));
    let mut snapshot = snapshots.load(&daemon.docked).unwrap().unwrap().snapshot;
    for workspace in &mut snapshot.workspaces {
        workspace.monitor = MonitorId::Internal;
    }
    snapshots
        .save("zz-other", &mut StoredSnapshot::new(snapshot))
        .unwrap();
    daemon
}

#[test]
fn deleting_the_profile_on_screen_moves_and_records_nothing_until_a_display_change() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = with_a_second_profile(&wm).await;
        let store = ProfileStore::new(daemon.dir.path().join("config"));
        let snapshots = SnapshotStore::new(daemon.dir.path().join("state"));
        crabrandr_core::manage::delete_profile(&store, &snapshots, &daemon.docked).unwrap();

        for _ in 0..2 {
            wm.emit(WmEvent::WorkspacesChanged);
            quiet().await;
            assert_eq!(wm.commands(), []);
            assert_eq!(
                daemon.recorded_for("zz-other", "2"),
                Some(MonitorId::Internal)
            );
        }

        // A later change of the display restores the other profile as usual.
        daemon.display.disconnect(&ConnectorName::new(DOCK));
        wm.show(&UNDOCKED, evacuated_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        daemon.display.connect(monitor(false));
        wm.show(&DOCKED, docked_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        let expected = WmCommand::MoveWorkspaceToOutput {
            workspace: "2".to_owned(),
            output: ConnectorName::new(PANEL),
        };
        assert!(wm.commands().contains(&expected), "{:?}", wm.commands());
    });
}

/// [`with_a_second_profile`] with the docked profile, the one on screen, deleted.
async fn after_a_delete(wm: &Wm) -> (Daemon, ProfileStore, SnapshotStore) {
    let daemon = with_a_second_profile(wm).await;
    // The daemon has seen both profiles.
    wm.emit(WmEvent::WorkspacesChanged);
    quiet().await;
    let store = ProfileStore::new(daemon.dir.path().join("config"));
    let snapshots = SnapshotStore::new(daemon.dir.path().join("state"));
    crabrandr_core::manage::delete_profile(&store, &snapshots, &daemon.docked).unwrap();
    (daemon, store, snapshots)
}

/// What `save` and a choice leave behind: the profile recorded as chosen.
fn choose(store: &ProfileStore, name: &str) {
    let fingerprint = store.profiles().load(name).unwrap().value.fingerprint;
    store.choose(&fingerprint, name).unwrap();
}

/// Arranges a new workspace `9` on the monitor and tells the daemon.
async fn arrange(wm: &Wm) {
    let mut state = docked_state();
    state.workspaces.push(workspace("9", DOCK, false, false));
    wm.show(&DOCKED, state);
    wm.emit(WmEvent::WorkspacesChanged);
    quiet().await;
}

/// The snapshot of `zz-other` as [`with_a_second_profile`] wrote it, set aside.
fn set_aside(daemon: &Daemon) -> bool {
    daemon
        .dir
        .path()
        .join("state/snapshots/zz-other.toml.aside-1")
        .exists()
}

#[test]
fn a_window_manager_restart_or_reconnect_after_a_delete_moves_nothing() {
    for restart in [true, false] {
        in_virtual_time(async {
            let wm = Wm::default();
            let (daemon, ..) = after_a_delete(&wm).await;
            // The first the daemon hears after the delete.
            if restart {
                wm.emit(WmEvent::Exiting);
            } else {
                wm.fake.emit(Err(WmError::Connection("gone".to_owned())));
            }
            quiet().await;
            quiet().await;
            assert_eq!(wm.commands(), [], "restart: {restart}");
            arrange(&wm).await;
            assert_eq!(wm.commands(), []);
            assert_eq!(
                daemon.recorded_for("zz-other", "2"),
                Some(MonitorId::Internal)
            );
            assert_eq!(daemon.recorded_for("zz-other", "9"), None);
        });
    }
}

#[test]
fn choosing_the_successor_ends_the_hold_without_moving_or_losing_anything() {
    // Before and after the daemon noticed the delete.
    for noticed in [true, false] {
        in_virtual_time(async {
            let wm = Wm::default();
            let (daemon, store, _) = after_a_delete(&wm).await;
            if noticed {
                arrange(&wm).await;
                assert_eq!(daemon.recorded_for("zz-other", "9"), None);
            }
            choose(&store, "zz-other");
            arrange(&wm).await;
            assert_eq!(wm.commands(), [], "noticed: {noticed}");
            assert_eq!(
                daemon.recorded_for("zz-other", "9"),
                Some(external_monitor())
            );
            assert!(set_aside(&daemon));
        });
    }
}

#[test]
fn saving_a_new_profile_ends_the_hold_after_a_delete() {
    in_virtual_time(async {
        let wm = Wm::default();
        let (daemon, store, _) = after_a_delete(&wm).await;
        arrange(&wm).await;

        let mut profile = store.profiles().load("zz-other").unwrap().value;
        profile.name = "saved".to_owned();
        store.profiles().create(profile).unwrap();
        choose(&store, "saved");
        arrange(&wm).await;

        assert_eq!(wm.commands(), []);
        assert_eq!(daemon.recorded_for("saved", "9"), Some(external_monitor()));
        assert_eq!(
            daemon.recorded_for("zz-other", "2"),
            Some(MonitorId::Internal)
        );
    });
}

#[test]
fn a_duplicate_or_rename_after_a_delete_does_not_end_the_hold() {
    for rename in [false, true] {
        in_virtual_time(async {
            let wm = Wm::default();
            let (daemon, store, snapshots) = after_a_delete(&wm).await;
            arrange(&wm).await;

            // Sorts first, so a duplicate records the successor as the choice.
            let (used, manage): (_, fn(_, _, _, _) -> _) = if rename {
                ("aaa", crabrandr_core::manage::rename_profile)
            } else {
                ("zz-other", crabrandr_core::manage::duplicate_profile)
            };
            manage(&store, &snapshots, "zz-other", "aaa").unwrap();
            arrange(&wm).await;

            assert_eq!(wm.commands(), [], "rename: {rename}");
            assert_eq!(daemon.recorded_for(used, "9"), None);
            assert!(!set_aside(&daemon));
        });
    }
}

#[test]
fn a_save_not_yet_seen_then_a_delete_and_duplicate_do_not_end_the_hold() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = with_a_second_profile(&wm).await;
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        let store = ProfileStore::new(daemon.dir.path().join("config"));
        let snapshots = SnapshotStore::new(daemon.dir.path().join("state"));
        // The daemon hears of none of the three before the next event.
        choose(&store, &daemon.docked);
        crabrandr_core::manage::delete_profile(&store, &snapshots, &daemon.docked).unwrap();
        crabrandr_core::manage::duplicate_profile(&store, &snapshots, "zz-other", "aaa").unwrap();
        arrange(&wm).await;

        assert_eq!(wm.commands(), []);
        assert_eq!(daemon.recorded_for("zz-other", "9"), None);
        assert!(!set_aside(&daemon));

        // A choice made from now on still ends it.
        choose(&store, "zz-other");
        arrange(&wm).await;
        assert_eq!(wm.commands(), []);
        assert!(set_aside(&daemon));
    });
}

#[test]
fn a_choice_file_that_was_unreadable_for_a_while_counts_no_choice() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = with_a_second_profile(&wm).await;
        let store = ProfileStore::new(daemon.dir.path().join("config"));
        let snapshots = SnapshotStore::new(daemon.dir.path().join("state"));
        let path = daemon.dir.path().join("config/preferred.toml");
        choose(&store, &daemon.docked);
        arrange(&wm).await;
        let readable = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, "[").unwrap();
        arrange(&wm).await;

        // Readable again, the same count, another name written by hand.
        let other = readable.replace(&format!("\"{}\"", daemon.docked), "\"zz-other\"");
        assert_ne!(other, readable);
        std::fs::write(&path, other).unwrap();
        crabrandr_core::manage::delete_profile(&store, &snapshots, &daemon.docked).unwrap();
        // The delete dropped nothing: the file names the successor already.
        arrange(&wm).await;

        assert_eq!(wm.commands(), []);
        assert!(!set_aside(&daemon));

        // The count seen before is still known: a choice made now ends the hold.
        choose(&store, "zz-other");
        arrange(&wm).await;
        assert_eq!(wm.commands(), []);
        assert!(set_aside(&daemon));
    });
}

#[test]
fn a_choice_ends_the_hold_also_if_the_choice_file_was_unreadable_at_the_restore() {
    // Whether the daemon saw the count between the repair and the first choice.
    for seen_before in [true, false] {
        in_virtual_time(async {
            let wm = Wm::default();
            let daemon = with_a_second_profile(&wm).await;
            let store = ProfileStore::new(daemon.dir.path().join("config"));
            let snapshots = SnapshotStore::new(daemon.dir.path().join("state"));
            let path = daemon.dir.path().join("config/preferred.toml");
            std::fs::write(&path, "[").unwrap();
            // A restore of the docked setup that never saw a count.
            daemon.display.disconnect(&ConnectorName::new(DOCK));
            wm.show(&UNDOCKED, evacuated_state());
            wm.emit(WmEvent::OutputsChanged);
            quiet().await;
            daemon.display.connect(monitor(false));
            wm.show(&DOCKED, docked_state());
            wm.emit(WmEvent::OutputsChanged);
            quiet().await;
            let moved = wm.commands();

            std::fs::remove_file(&path).unwrap();
            crabrandr_core::manage::delete_profile(&store, &snapshots, &daemon.docked).unwrap();
            if seen_before {
                arrange(&wm).await;
            }
            choose(&store, "zz-other");
            arrange(&wm).await;
            // A first choice made while no count was known only gives the count.
            assert_eq!(set_aside(&daemon), seen_before);
            if !seen_before {
                choose(&store, "zz-other");
                arrange(&wm).await;
            }

            assert!(set_aside(&daemon), "seen before: {seen_before}");
            assert_eq!(
                daemon.recorded_for("zz-other", "9"),
                Some(external_monitor())
            );
            assert_eq!(wm.commands(), moved);
        });
    }
}

/// A third profile of the docked setup, a copy of `zz-other`.
fn add_another(store: &ProfileStore) {
    let mut profile = store.profiles().load("zz-other").unwrap().value;
    profile.name = "zzz-more".to_owned();
    store.profiles().create(profile).unwrap();
}

#[test]
fn choosing_the_successor_ends_the_hold_also_after_another_profile_was_added() {
    for added_while_held in [true, false] {
        in_virtual_time(async {
            let wm = Wm::default();
            let daemon = with_a_second_profile(&wm).await;
            wm.emit(WmEvent::WorkspacesChanged);
            quiet().await;
            let store = ProfileStore::new(daemon.dir.path().join("config"));
            let snapshots = SnapshotStore::new(daemon.dir.path().join("state"));
            if !added_while_held {
                add_another(&store);
            }
            crabrandr_core::manage::delete_profile(&store, &snapshots, &daemon.docked).unwrap();
            arrange(&wm).await;
            if added_while_held {
                add_another(&store);
                arrange(&wm).await;
            }
            assert_eq!(daemon.recorded_for("zz-other", "9"), None);

            choose(&store, "zz-other");
            arrange(&wm).await;

            assert_eq!(wm.commands(), []);
            assert_eq!(
                daemon.recorded_for("zz-other", "9"),
                Some(external_monitor()),
                "added while held: {added_while_held}"
            );
            assert!(set_aside(&daemon));
        });
    }
}

#[test]
fn a_profile_added_and_the_successor_chosen_before_the_delete_is_seen_end_no_hold() {
    in_virtual_time(async {
        let wm = Wm::default();
        let (daemon, store, _) = after_a_delete(&wm).await;
        add_another(&store);
        choose(&store, "zz-other");
        arrange(&wm).await;

        assert_eq!(wm.commands(), []);
        assert_eq!(
            daemon.recorded_for("zz-other", "9"),
            Some(external_monitor())
        );
        assert!(set_aside(&daemon));
    });
}

#[test]
fn choosing_a_successor_that_a_duplicate_already_recorded_ends_the_hold() {
    in_virtual_time(async {
        let wm = Wm::default();
        let (daemon, store, snapshots) = after_a_delete(&wm).await;
        arrange(&wm).await;
        crabrandr_core::manage::duplicate_profile(&store, &snapshots, "zz-other", "aaa").unwrap();
        arrange(&wm).await;

        choose(&store, "zz-other");
        arrange(&wm).await;

        assert_eq!(wm.commands(), []);
        assert_eq!(
            daemon.recorded_for("zz-other", "9"),
            Some(external_monitor())
        );
        assert!(set_aside(&daemon));
    });
}

#[test]
fn deleting_the_copy_made_during_a_hold_keeps_it_held() {
    in_virtual_time(async {
        let wm = Wm::default();
        let (daemon, store, snapshots) = after_a_delete(&wm).await;
        arrange(&wm).await;
        crabrandr_core::manage::duplicate_profile(&store, &snapshots, "zz-other", "aaa").unwrap();
        arrange(&wm).await;

        crabrandr_core::manage::delete_profile(&store, &snapshots, "aaa").unwrap();
        arrange(&wm).await;

        assert_eq!(wm.commands(), []);
        assert_eq!(daemon.recorded_for("zz-other", "9"), None);
        assert!(!set_aside(&daemon));
    });
}

#[test]
fn a_choice_made_during_a_hold_while_paused_takes_effect_after_resume() {
    in_virtual_time(async {
        let wm = Wm::default();
        let (daemon, store, _) = after_a_delete(&wm).await;
        arrange(&wm).await;
        pause(&daemon).await;
        choose(&store, "zz-other");
        arrange(&wm).await;
        assert!(!set_aside(&daemon));
        assert_eq!(
            daemon.recorded_for("zz-other", "2"),
            Some(MonitorId::Internal)
        );

        daemon.pause.resume().unwrap();
        arrange(&wm).await;

        assert_eq!(wm.commands(), []);
        assert_eq!(
            daemon.recorded_for("zz-other", "9"),
            Some(external_monitor())
        );
        assert!(set_aside(&daemon));
    });
}

#[test]
fn a_paused_daemon_that_has_not_seen_the_delete_records_the_chosen_successor() {
    in_virtual_time(async {
        let wm = Wm::default();
        let (daemon, store, _) = after_a_delete(&wm).await;
        pause(&daemon).await;
        choose(&store, "zz-other");
        arrange(&wm).await;

        assert_eq!(wm.commands(), []);
        assert_eq!(
            daemon.recorded_for("zz-other", "9"),
            Some(external_monitor())
        );
        assert!(set_aside(&daemon));
    });
}

#[test]
fn renaming_the_profile_on_screen_moves_nothing_and_goes_on_recording() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        let store = ProfileStore::new(daemon.dir.path().join("config"));
        let snapshots = SnapshotStore::new(daemon.dir.path().join("state"));
        crabrandr_core::manage::rename_profile(&store, &snapshots, &daemon.docked, "renamed")
            .unwrap();

        let mut state = docked_state();
        state.workspaces.push(workspace("9", DOCK, false, false));
        // Arranged after the rename: the old snapshot must not undo it.
        state.workspaces[0].output = ConnectorName::new(DOCK);
        state.workspaces[0].visible = false;
        state.workspaces.push(workspace("8", PANEL, true, false));
        wm.show(&DOCKED, state);
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_eq!(wm.commands(), []);
        assert_eq!(
            daemon.recorded_for("renamed", "9"),
            Some(external_monitor())
        );
    });
}

#[test]
fn nothing_is_restored_before_the_first_look_at_the_setup() {
    in_virtual_time(async {
        let dir = TempDir::new();
        let display = laptop_only();
        save_profile(&dir, &laptop_only(), extended());
        let events = Events::default();
        let applies = Applies::start(
            display_config(dir.path(), &display),
            events.clone(),
            PauseState::in_memory(events.clone()),
        )
        .await;
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let config = WmConfig {
            connect: wm.connector(),
            state_dir: dir.path().join("state"),
            session_file: Some(dir.path().join("wm.session")),
            restore: RestoreConfig {
                workspaces: true,
                windows: true,
                focus: true,
            },
            settle: DEBOUNCE,
        };
        tokio::spawn(
            WmLoop::new(applies.clone(), events, config)
                .polling(POLL)
                .run(),
        );
        quiet().await;
        assert!(
            !applies.wm().tracker().is_tracking(),
            "restored before the match loop looked"
        );
        // The look wakes the task, though nothing else happens.
        applies.wm().looked(None);
        quiet().await;
        assert!(applies.wm().tracker().is_tracking());
    });
}

#[test]
fn a_recovery_at_start_is_not_taken_for_the_users_apply() {
    in_virtual_time(async {
        let dir = TempDir::new();
        let display = laptop_only();
        // A trial that its daemon never ended.
        let mut engine = Engine::new(
            dir.path().join("config"),
            dir.path().join("state"),
            Settings::default(),
            Box::new(SystemClock),
        );
        let request = ApplyRequest {
            source: LayoutSource::Layout(extended()),
            save: false,
            lid: Some(LidReading::Lid(LidState::Open)),
            expect: None,
        };
        engine
            .trial_apply(&mut display.backend(), &request)
            .unwrap();
        let setup = engine
            .setup_fingerprint(&display.backend(), Some(LidReading::Lid(LidState::Open)))
            .expect("the setup");
        drop(engine);
        let events = Events::default();
        let pause = PauseState::in_memory(events.clone());
        pause.pause(Duration::ZERO).await.unwrap();
        let applied = display.applied().len();
        let applies = Applies::start(display_config(dir.path(), &display), events, pause).await;
        assert!(display.applied().len() > applied, "nothing recovered");
        assert!(!applies.wm().may_move(&setup));
    });
}

// --- Paused (R-DMN-5) ----------------------------------------------------------------------

async fn pause(daemon: &Daemon) {
    daemon.pause.pause(Duration::from_secs(1)).await.unwrap();
}

/// Nothing is moved, and the snapshot of the docked setup is as it was before the pause.
fn assert_untouched(daemon: &Daemon, wm: &Wm) {
    assert_eq!(wm.commands(), []);
    assert_eq!(daemon.recorded("2"), Some(external_monitor()));
    assert_eq!(daemon.recorded("3"), None);
    assert!(!daemon.applies.wm().tracker().is_tracking());
}

#[test]
fn a_paused_daemon_records_what_the_user_arranges_while_the_outputs_stay() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        pause(&daemon).await;

        wm.show(&DOCKED, flickered_state());
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_eq!(wm.commands(), []);
        assert_eq!(daemon.recorded("2"), Some(MonitorId::Internal));
    });
}

#[test]
fn a_change_seen_while_paused_is_neither_restored_nor_recorded() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        pause(&daemon).await;

        wm.show(&DOCKED, flickered_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        assert_untouched(&daemon, &wm);

        daemon.pause.resume().unwrap();
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_untouched(&daemon, &wm);

        // Nothing spins while it stays that way.
        let reads = wm.shared.lock().unwrap().reads;
        quiet().await;
        assert_eq!(wm.shared.lock().unwrap().reads, reads);

        // A change seen while active is restored again.
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        assert!(wm.commands().contains(&move_to_dock()));
    });
}

/// A change seen while paused, `resume`d: recording is held back.
async fn held_by_the_pause(wm: &Wm) -> Daemon {
    wm.show(&DOCKED, docked_state());
    let daemon = Daemon::start(wm.connector()).await;
    quiet().await;
    pause(&daemon).await;
    wm.show(&DOCKED, flickered_state());
    wm.emit(WmEvent::OutputsChanged);
    quiet().await;
    daemon
}

#[test]
fn a_held_back_restore_is_logged_once_and_says_that_resume_alone_does_not_end_it() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = crate::testutil::capture_log(subscriber);
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = held_by_the_pause(&wm).await;
        daemon.pause.resume().unwrap();
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text.matches("`resume` alone does not").count(), 1, "{text}");
        assert!(text.contains("INFO"), "{text}");

        // A change seen while active ends the hold, and a later hold is logged again.
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        assert!(wm.commands().contains(&move_to_dock()));
        pause(&daemon).await;
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text.matches("`resume` alone does not").count(), 2, "{text}");
    });
}

#[test]
fn a_restart_of_the_window_manager_does_not_end_a_hold_by_the_pause() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = held_by_the_pause(&wm).await;
        daemon.pause.resume().unwrap();
        restart(&wm);
        quiet().await;
        assert_untouched(&daemon, &wm);
        wm.emit(WmEvent::Resync);
        quiet().await;
        assert_untouched(&daemon, &wm);
    });
}

#[test]
fn a_display_that_reconnects_while_a_restore_is_held_is_not_a_setup_change() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = held_by_the_pause(&wm).await;
        daemon.pause.resume().unwrap();
        // The watch of the display starts anew: changes may have been missed, which lifts
        // nothing (R-DMN-5).
        daemon.display.drop_connection();
        quiet().await;
        quiet().await;
        assert_untouched(&daemon, &wm);
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_untouched(&daemon, &wm);
    });
}

#[test]
fn a_display_watch_that_starts_anew_suspends_recording_until_a_restore() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        assert!(daemon.applies.wm().tracker().is_tracking());

        // The window manager shows something else, and changes were missed meanwhile: no
        // event comes for it.
        wm.show(&DOCKED, flickered_state());
        daemon.display.drop_connection();
        quiet().await;
        quiet().await;
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));
    });
}

#[test]
fn a_connection_lost_after_a_pause_does_not_bring_the_restore_back() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        pause(&daemon).await;
        wm.show(&DOCKED, flickered_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        daemon.pause.resume().unwrap();

        wm.fake
            .fail_next(Call::Outputs, WmError::Connection("gone".to_owned()));
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        quiet().await;
        assert_untouched(&daemon, &wm);
    });
}

#[test]
fn a_pause_before_the_window_manager_has_the_outputs_keeps_the_snapshot() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        wm.show(&UNDOCKED, evacuated_state());
        daemon.display.disconnect(&ConnectorName::new(DOCK));
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        // Re-docked and applied, all while active.
        daemon.display.connect(monitor(false));
        quiet().await;
        assert!(daemon.shows(&extended_resolved()));
        pause(&daemon).await;

        wm.show(&DOCKED, evacuated_state());
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_untouched(&daemon, &wm);

        daemon.pause.resume().unwrap();
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_untouched(&daemon, &wm);
    });
}

#[test]
fn an_apply_made_by_resume_is_followed_by_a_restore() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        wm.show(&UNDOCKED, evacuated_state());
        daemon.display.disconnect(&ConnectorName::new(DOCK));
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        pause(&daemon).await;
        // Plugged in again, unlit: held back by the pause.
        daemon.display.connect(monitor(false));
        quiet().await;
        assert!(!daemon.shows(&extended_resolved()));
        wm.show(&DOCKED, evacuated_state());
        daemon.pause.resume().unwrap();
        quiet().await;
        assert!(daemon.shows(&extended_resolved()));
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
    });
}

#[test]
fn a_client_apply_while_paused_is_followed_by_a_restore() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        pause(&daemon).await;

        wm.show(&DOCKED, flickered_state());
        daemon.apply_extended().await;
        quiet().await;
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
    });
}

#[test]
fn a_confirmed_trial_while_paused_is_followed_by_a_restore() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        pause(&daemon).await;

        wm.show(&DOCKED, flickered_state());
        let params = TrialApplyParams {
            target: Target::Layout { layout: extended() },
            timeout_secs: 30,
            expect: None,
        };
        let response = daemon.applies.trial_apply(1, params).await;
        assert!(matches!(response, Response::Ok { .. }), "{response:?}");
        let response = daemon.applies.confirm(2).await;
        assert!(matches!(response, Response::Ok { .. }), "{response:?}");
        quiet().await;
        assert!(
            wm.commands().contains(&move_to_dock()),
            "{:?}",
            wm.commands()
        );
    });
}

#[test]
fn a_users_restore_that_could_not_run_is_dropped_when_the_setup_changes() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;
        pause(&daemon).await;

        // i3 shows neither the outputs of the apply nor, later, those of the panel alone.
        wm.show(&[(PANEL, false), (DOCK, false)], evacuated_state());
        daemon.apply_extended().await;
        quiet().await;
        daemon.display.disconnect(&ConnectorName::new(DOCK));
        quiet().await;
        daemon.display.connect(monitor(true));
        quiet().await;
        wm.show(&DOCKED, flickered_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        assert_eq!(wm.commands(), []);
    });
}

#[test]
fn a_pause_stops_a_restore_that_is_running() {
    in_virtual_time(async {
        let wm = Wm::default();
        wm.show(&DOCKED, docked_state());
        let daemon = Daemon::start(wm.connector()).await;
        quiet().await;

        let pause = daemon.pause.clone();
        wm.shared.lock().unwrap().on_execute = Some(Box::new(move |_| {
            let pause = pause.clone();
            // Nothing is running that the pause would wait for, so this is at once.
            let mut paused = std::pin::pin!(pause.pause(Duration::ZERO));
            let waker = std::task::Waker::noop();
            let _ = paused
                .as_mut()
                .poll(&mut std::task::Context::from_waker(waker));
        }));
        wm.show(&DOCKED, flickered_state());
        wm.emit(WmEvent::OutputsChanged);
        quiet().await;
        assert!(daemon.pause.is_paused());
        assert_eq!(wm.commands().len(), 1, "{:?}", wm.commands());
        // Half restored: never recorded (R-WM-2).
        wm.emit(WmEvent::WorkspacesChanged);
        quiet().await;
        assert_eq!(daemon.recorded("2"), Some(external_monitor()));
        assert_eq!(daemon.recorded("3"), None);
        assert!(!daemon.applies.wm().tracker().is_tracking());
    });
}

// --- Workspaces new in a session (R-WM-8) ---------------------------------------------------

/// A window manager that has just started.
const YOUNG: Option<Duration> = Some(Duration::from_secs(3));

fn move_ws(name: &str, output: &str) -> WmCommand {
    WmCommand::MoveWorkspaceToOutput {
        workspace: name.to_owned(),
        output: ConnectorName::new(output),
    }
}

/// [`docked_state`] with workspace `name` on `output` too.
fn with(name: &str, output: &str) -> WmState {
    let mut state = docked_state();
    state.workspaces.push(workspace(name, output, false, false));
    state.windows.push(Window {
        id: WindowId {
            container: ContainerId::new(8),
            x11: X11WindowId::new(0x40_0008),
        },
        ..window(name)
    });
    state
}

/// The user arranges `state`, or opens or closes what makes it.
async fn change(wm: &Wm, state: WmState) {
    wm.show(&DOCKED, state);
    wm.emit(WmEvent::WorkspacesChanged);
    quiet().await;
}

/// A daemon that remembers `5`, now closed, on the monitor.
async fn remembering(wm: &Wm, workspaces: bool) -> Daemon {
    wm.show(&DOCKED, docked_state());
    let daemon = Daemon::start_with(wm.connector(), None, workspaces).await;
    quiet().await;
    change(wm, with("5", DOCK)).await;
    assert_eq!(daemon.recorded("5"), Some(external_monitor()));
    change(wm, docked_state()).await;
    assert_eq!(wm.commands(), []);
    daemon
}

/// The window manager exits, and a new one shows `state` from the start.
async fn new_session(wm: &Wm, id: u32, age: Option<Duration>, state: WmState) {
    wm.emit(WmEvent::Exiting);
    wm.fake.set_process(Some(id));
    wm.fake.set_age(age);
    wm.show(&DOCKED, state);
    quiet().await;
}

#[test]
fn a_workspace_new_in_a_session_is_put_on_its_monitor_once() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        new_session(&wm, 2, YOUNG, docked_state()).await;
        let before = wm.commands().len();

        change(&wm, with("5", PANEL)).await;
        assert!(wm.commands()[before..].contains(&move_ws("5", DOCK)));
        assert_eq!(daemon.recorded("5"), Some(external_monitor()));
        let placed = wm.commands().len();

        // From then on it is the user's: moved, and closed and opened again.
        wm.emit(WmEvent::WorkspacesArranged);
        change(&wm, with("5", PANEL)).await;
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
        change(&wm, docked_state()).await;
        change(&wm, with("5", DOCK)).await;
        assert_eq!(wm.commands().len(), placed, "{:?}", wm.commands());
        assert_eq!(daemon.recorded("5"), Some(external_monitor()));
    });
}

#[test]
fn a_workspace_the_user_moved_before_the_daemon_looked_stays() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        new_session(&wm, 2, YOUNG, docked_state()).await;
        let before = wm.commands().len();
        wm.emit(WmEvent::WorkspacesChanged);
        wm.emit(WmEvent::WorkspacesArranged);
        wm.show(&DOCKED, with("5", PANEL));
        quiet().await;
        assert_eq!(wm.commands().len(), before, "{:?}", wm.commands());
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
    });
}

/// Also when the daemon looks late because a restore waits for the display to settle.
#[test]
fn a_workspace_the_user_moved_before_a_restore_stays() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        new_session(&wm, 2, YOUNG, docked_state()).await;
        daemon.apply_extended().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!daemon.applies.wm().tracker().is_tracking());
        wm.show(&DOCKED, with("5", PANEL));
        wm.emit(WmEvent::WorkspacesArranged);
        quiet().await;
        assert!(daemon.applies.wm().tracker().is_tracking());
        assert!(!wm.commands().contains(&move_ws("5", DOCK)));
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
    });
}

/// The moves of the restore itself do not count as the user's.
#[test]
fn a_restore_that_moves_others_leaves_a_new_workspace_to_be_placed() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        let events = wm.clone();
        wm.shared.lock().unwrap().on_execute = Some(Box::new(move |command| {
            if matches!(command, WmCommand::MoveWorkspaceToOutput { .. }) {
                events.emit(WmEvent::WorkspacesArranged);
            }
        }));
        let mut state = evacuated_state();
        state.workspaces.push(workspace("5", PANEL, false, false));
        state.windows.extend(with("5", PANEL).windows.pop());
        new_session(&wm, 2, YOUNG, state).await;
        assert!(wm.commands().contains(&move_to_dock()));
        assert!(wm.commands().contains(&move_ws("5", DOCK)));
        assert_eq!(daemon.recorded("5"), Some(external_monitor()));
    });
}

/// A move by the user while the daemon carries out a command of its own counts.
#[test]
fn a_workspace_the_user_moved_during_a_restore_stays() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        let events = wm.clone();
        wm.shared.lock().unwrap().on_execute = Some(Box::new(move |command| {
            if *command == move_to_dock() {
                events.emit(WmEvent::WorkspacesArranged);
                events.emit(WmEvent::WorkspacesArranged);
            }
        }));
        let mut state = evacuated_state();
        state.workspaces.push(workspace("5", PANEL, false, false));
        state.windows.extend(with("5", PANEL).windows.pop());
        new_session(&wm, 2, YOUNG, state).await;
        assert!(wm.commands().contains(&move_to_dock()));
        assert!(!wm.commands().contains(&move_ws("5", DOCK)));
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
    });
}

/// What the snapshot has as visible may be long gone when a restore was due.
#[test]
fn an_old_snapshot_does_not_cover_what_is_there() {
    for settling in [false, true] {
        in_virtual_time(async {
            let wm = Wm::default();
            let daemon = remembering(&wm, true).await;
            new_session(&wm, 2, YOUNG, docked_state()).await;
            if settling {
                daemon.apply_extended().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert_eq!(daemon.applies.wm().tracker().is_tracking(), !settling);
            // `1` was empty and is closed; `7` has a window and was opened before `5`.
            let mut state = with("5", PANEL);
            state.workspaces[0] = workspace("7", PANEL, false, false);
            state.workspaces[1].focused = false;
            state.workspaces[2] = workspace("5", PANEL, true, true);
            state.windows.push(Window {
                id: WindowId {
                    container: ContainerId::new(9),
                    x11: X11WindowId::new(0x40_0009),
                },
                ..window("7")
            });
            change(&wm, state).await;
            let commands = wm.commands();
            assert!(commands.contains(&move_ws("5", DOCK)), "{commands:?}");
            let again = WmCommand::FocusWorkspace {
                workspace: "1".to_owned(),
            };
            assert_eq!(commands.contains(&again), !settling, "{commands:?}");
        });
    }
}

/// The daemon replaces a workspace that i3 made up, and looks again: what the user moved is
/// not taken for new then.
#[test]
fn a_workspace_the_user_moved_stays_while_another_one_is_replaced() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        change(&wm, with("6", DOCK)).await;
        change(&wm, docked_state()).await;
        new_session(&wm, 2, YOUNG, docked_state()).await;
        let mut state = with("5", PANEL);
        state.workspaces[0] = workspace("6", PANEL, true, false);
        wm.emit(WmEvent::WorkspacesArranged);
        change(&wm, state).await;
        let commands = wm.commands();
        let again = WmCommand::FocusWorkspace {
            workspace: "1".to_owned(),
        };
        assert!(commands.contains(&again), "{commands:?}");
        assert!(!commands.contains(&move_ws("5", DOCK)), "{commands:?}");
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
    });
}

/// `5` is there, on its monitor, at the same look that finds `6` new on the wrong one, and is
/// closed right after that. It was there, so it has had its placement.
#[test]
fn a_workspace_that_is_there_while_another_one_is_placed_was_used() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        change(&wm, with("6", PANEL)).await;
        change(&wm, docked_state()).await;
        new_session(&wm, 2, YOUNG, docked_state()).await;
        wm.shared.lock().unwrap().covered = Some("5".to_owned());
        let mut state = with("6", DOCK);
        state.workspaces.push(workspace("5", DOCK, false, false));
        change(&wm, state).await;
        assert!(wm.commands().contains(&move_ws("6", PANEL)));
        change(&wm, with("5", PANEL)).await;
        let commands = wm.commands();
        assert!(!commands.contains(&move_ws("5", DOCK)), "{commands:?}");
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
    });
}

/// What the user moved before the connection was lost counts as long as the session goes on.
#[test]
fn a_move_before_the_connection_was_lost_counts_in_the_same_session_only() {
    for same in [true, false] {
        in_virtual_time(async {
            let wm = Wm::default();
            let _daemon = remembering(&wm, true).await;
            new_session(&wm, 2, YOUNG, docked_state()).await;
            wm.show(&DOCKED, with("5", PANEL));
            wm.emit(WmEvent::WorkspacesArranged);
            if !same {
                wm.fake.set_process(Some(3));
            }
            wm.fake.close_subscriptions();
            quiet().await;
            quiet().await;
            let moved = wm.commands().contains(&move_ws("5", DOCK));
            assert_eq!(moved, !same, "{:?}", wm.commands());
        });
    }
}

/// What is there when the daemon meets a window manager that has run for a while stays; what
/// is opened after that is new.
#[test]
fn in_a_running_session_only_what_appears_later_is_new() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        change(&wm, with("6", DOCK)).await;
        change(&wm, docked_state()).await;
        new_session(&wm, 2, Some(Duration::from_secs(3600)), with("5", PANEL)).await;
        assert!(!wm.commands().contains(&move_ws("5", DOCK)));
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));

        change(&wm, with("6", PANEL)).await;
        assert!(wm.commands().contains(&move_ws("6", DOCK)));
    });
}

#[test]
fn a_restart_in_place_moves_no_workspace_that_is_new() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        new_session(&wm, 2, YOUNG, docked_state()).await;
        let before = wm.commands().len();
        // Opened right before the restart, so not looked at yet.
        wm.show(&DOCKED, with("5", PANEL));
        restart(&wm);
        quiet().await;
        assert_eq!(wm.commands().len(), before, "{:?}", wm.commands());
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
    });
}

#[test]
fn nothing_new_is_moved_while_paused_nor_for_that_after_resume() {
    for held in [false, true] {
        in_virtual_time(async {
            let wm = Wm::default();
            let daemon = remembering(&wm, true).await;
            new_session(&wm, 2, YOUNG, docked_state()).await;
            let before = wm.commands().len();
            pause(&daemon).await;
            if held {
                wm.emit(WmEvent::OutputsChanged);
            }
            change(&wm, with("5", PANEL)).await;
            if !held {
                // Recording goes on, with `5` where it was opened.
                assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
            }
            daemon.pause.resume().unwrap();
            quiet().await;
            change(&wm, with("5", PANEL)).await;
            if held {
                // Seen while not paused, so it is restored; `5` is not the snapshot's.
                wm.emit(WmEvent::OutputsChanged);
                quiet().await;
                assert!(daemon.applies.wm().tracker().is_tracking());
            }
            let commands = wm.commands()[before..].to_vec();
            assert!(!commands.contains(&move_ws("5", DOCK)), "{commands:?}");
        });
    }
}

#[test]
fn a_workspace_opened_during_a_trial_stays() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        new_session(&wm, 2, YOUNG, docked_state()).await;
        let before = wm.commands().len();
        let params = TrialApplyParams {
            target: Target::Layout { layout: extended() },
            timeout_secs: 60,
            expect: None,
        };
        let response = daemon.applies.trial_apply(1, params).await;
        assert!(matches!(response, Response::Ok { .. }), "{response:?}");
        change(&wm, with("5", PANEL)).await;
        assert!(daemon.applies.trial_running());
        assert_eq!(wm.commands().len(), before, "moved during the trial");

        let response = daemon.applies.revert(2).await;
        assert!(matches!(response, Response::Ok { .. }), "{response:?}");
        quiet().await;
        assert!(daemon.applies.wm().tracker().is_tracking());
        assert!(!wm.commands().contains(&move_ws("5", DOCK)));
    });
}

#[test]
fn with_restore_workspaces_off_nothing_new_is_moved() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, false).await;
        new_session(&wm, 2, YOUNG, docked_state()).await;
        change(&wm, with("5", PANEL)).await;
        assert!(!wm.commands().contains(&move_ws("5", DOCK)));
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
    });
}

/// Also over what was on screen when the last session ended.
#[test]
fn an_assignment_in_the_configuration_wins_in_a_new_session() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        change(&wm, with("6", DOCK)).await;
        wm.fake.set_assigned(&["5", "6"]);
        new_session(&wm, 2, YOUNG, with("6", PANEL)).await;
        change(&wm, with("5", PANEL)).await;
        let commands = wm.commands();
        for name in ["5", "6"] {
            assert!(!commands.contains(&move_ws(name, DOCK)), "{commands:?}");
        }
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
    });
}

// --- The first dock of a session (R-WM-8 by profile) ------------------------------------------

/// `1`, `2` and `5` on the panel, each with a window, and nothing else.
fn opened_undocked() -> WmState {
    let mut state = with("5", PANEL);
    state.workspaces[1] = workspace("2", PANEL, false, false);
    state.workspaces[0].focused = true;
    state
}

/// The same with the workspace i3 makes for the monitor that comes.
fn just_docked() -> WmState {
    let mut state = opened_undocked();
    state.workspaces.push(workspace("3", DOCK, true, false));
    state
}

/// A session that begins undocked; `5` is remembered on the monitor and not in the docked
/// snapshot any more.
async fn undocked_session(wm: &Wm, workspaces: bool) -> Daemon {
    let daemon = remembering(wm, workspaces).await;
    change(wm, with("6", DOCK)).await;
    change(wm, docked_state()).await;
    undock(&daemon, wm, docked_state()).await;
    wm.emit(WmEvent::Exiting);
    wm.fake.set_process(Some(2));
    wm.fake.set_age(YOUNG);
    wm.show(&UNDOCKED, opened_undocked());
    quiet().await;
    daemon
}

async fn undock(daemon: &Daemon, wm: &Wm, state: WmState) {
    daemon.display.remove(&ConnectorName::new(DOCK));
    let mut state = state;
    for w in &mut state.workspaces {
        w.output = ConnectorName::new(PANEL);
    }
    wm.show(&UNDOCKED, state);
    wm.emit(WmEvent::OutputsChanged);
    quiet().await;
}

async fn dock(daemon: &Daemon, wm: &Wm, state: WmState) {
    daemon.display.connect(monitor(true));
    wm.show(&DOCKED, state);
    wm.emit(WmEvent::OutputsChanged);
    quiet().await;
}

fn moves(wm: &Wm, name: &str) -> usize {
    let commands = wm.commands();
    let to_dock = move_ws(name, DOCK);
    commands.iter().filter(|c| **c == to_dock).count()
}

fn moves_5(wm: &Wm) -> usize {
    moves(wm, "5")
}

#[test]
fn what_was_opened_undocked_goes_to_its_docked_place_at_the_first_dock_only() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = undocked_session(&wm, true).await;
        // Renamed something, which is not an arrangement of the docked profile.
        wm.emit(WmEvent::WorkspacesArranged);
        quiet().await;
        assert_eq!(moves_5(&wm), 0);
        dock(&daemon, &wm, just_docked()).await;
        assert_eq!(moves_5(&wm), 1, "{:?}", wm.commands());
        assert_eq!(daemon.recorded("5"), Some(external_monitor()));

        // By hand, then closed: it is not put there again.
        wm.emit(WmEvent::WorkspacesArranged);
        change(&wm, with("5", PANEL)).await;
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
        undock(&daemon, &wm, opened_undocked()).await;
        dock(&daemon, &wm, just_docked()).await;
        assert_eq!(moves_5(&wm), 1, "{:?}", wm.commands());
        assert_eq!(daemon.recorded("5"), Some(MonitorId::Internal));
    });
}

#[test]
fn a_first_dock_while_paused_or_switched_off_moves_nothing_then_or_later() {
    for paused in [true, false] {
        in_virtual_time(async {
            let wm = Wm::default();
            let daemon = undocked_session(&wm, paused).await;
            if paused {
                pause(&daemon).await;
            }
            dock(&daemon, &wm, just_docked()).await;
            if paused {
                assert!(!daemon.applies.wm().tracker().is_tracking());
                // What the user arranged while it was paused is the user's. `6` comes later.
                undock(&daemon, &wm, opened_undocked()).await;
                daemon.pause.resume().unwrap();
                quiet().await;
                let mut state = just_docked();
                state.workspaces.push(workspace("6", PANEL, false, false));
                state.windows.push(Window {
                    id: WindowId {
                        container: ContainerId::new(9),
                        x11: X11WindowId::new(0x40_0009),
                    },
                    ..window("6")
                });
                dock(&daemon, &wm, state).await;
                assert!(daemon.applies.wm().tracker().is_tracking());
                assert_eq!(moves(&wm, "6"), 1, "{:?}", wm.commands());
            }
            assert_eq!(moves_5(&wm), 0, "{:?}", wm.commands());
        });
    }
}

/// What the user moves with one profile on screen is no arrangement of the next one, also if
/// the daemon could not record it.
#[test]
fn an_arrangement_of_another_profile_does_not_keep_a_first_dock_from_placing() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = undocked_session(&wm, true).await;
        pause(&daemon).await;
        wm.emit(WmEvent::OutputsChanged);
        wm.emit(WmEvent::WorkspacesArranged);
        quiet().await;
        assert!(!daemon.applies.wm().tracker().is_tracking());
        daemon.pause.resume().unwrap();
        dock(&daemon, &wm, just_docked()).await;
        assert_eq!(moves_5(&wm), 1, "{:?}", wm.commands());
    });
}

/// Also when no profile matches the setup without the monitor, so that the daemon meets a
/// window manager that has run for a while only when the monitor comes.
#[test]
fn a_first_dock_after_a_setup_without_a_profile_places_what_is_there() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = remembering(&wm, true).await;
        let store = ProfileStore::new(daemon.dir.path().join("config"));
        for stored in store.profiles().list().unwrap().items {
            let name = stored.value.name;
            if name != daemon.docked && name != daemon.closed {
                store.profiles().delete(&name).unwrap();
            }
        }
        wm.emit(WmEvent::Exiting);
        undock(&daemon, &wm, docked_state()).await;
        wm.fake.set_process(Some(2));
        wm.fake.set_age(Some(Duration::from_secs(3600)));
        assert!(daemon.applies.active_profile().await.is_none());
        dock(&daemon, &wm, just_docked()).await;
        assert_eq!(moves_5(&wm), 1, "{:?}", wm.commands());
        assert_eq!(daemon.recorded("5"), Some(external_monitor()));
    });
}

/// A rename is no first time.
#[test]
fn a_renamed_profile_goes_on_with_the_workspaces_it_had() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = undocked_session(&wm, true).await;
        dock(&daemon, &wm, just_docked()).await;
        wm.emit(WmEvent::WorkspacesArranged);
        change(&wm, with("5", DOCK)).await;
        change(&wm, docked_state()).await;
        assert_eq!(moves_5(&wm), 1);
        let store = ProfileStore::new(daemon.dir.path().join("config"));
        store.profiles().rename(&daemon.docked, "renamed").unwrap();
        SnapshotStore::new(daemon.dir.path().join("state"))
            .rename(&daemon.docked, "renamed")
            .unwrap();
        change(&wm, with("5", PANEL)).await;
        assert_eq!(moves_5(&wm), 1, "{:?}", wm.commands());
        assert_eq!(
            daemon.recorded_for("renamed", "5"),
            Some(MonitorId::Internal)
        );
    });
}

/// `7` on the panel with the focus and `8` on the monitor, both empty and made by the window
/// manager at its start.
fn just_started() -> WmState {
    WmState {
        workspaces: vec![
            workspace("7", PANEL, true, true),
            workspace("8", DOCK, true, false),
        ],
        windows: Vec::new(),
    }
}

/// The monitors show what they showed when the last session ended, unless a part of it is
/// switched off, the daemon is paused, or it cannot be told what the window manager made.
#[test]
fn a_new_session_shows_what_the_last_one_showed() {
    for case in ["", "paused", "workspaces off", "unknown"] {
        in_virtual_time(async {
            let wm = Wm::default();
            let daemon = remembering(&wm, case != "workspaces off").await;
            if case != "unknown" {
                wm.fake.set_made_up(&["7", "8"]);
            }
            if case == "paused" {
                pause(&daemon).await;
            }
            new_session(&wm, 2, YOUNG, just_started()).await;
            let shows = |name: &str| {
                let workspace = name.to_owned();
                wm.commands()
                    .contains(&WmCommand::FocusWorkspace { workspace })
            };
            assert_eq!(shows("1") && shows("2"), case.is_empty(), "{case}");
            assert_eq!(shows("1") || shows("2"), case.is_empty(), "{case}");
        });
    }
}

/// The names count for the first restore of the session, not for the first dock in it.
#[test]
fn a_first_dock_later_in_a_session_opens_nothing_and_keeps_the_focus() {
    in_virtual_time(async {
        let wm = Wm::default();
        let daemon = undocked_session(&wm, true).await;
        let before = wm.commands().len();
        wm.fake.set_made_up(&["1", "3"]);
        let mut state = just_docked();
        state.workspaces.retain(|w| w.name != "2");
        state.windows.retain(|w| w.workspace != "2");
        dock(&daemon, &wm, state).await;
        let commands = wm.commands()[before..].to_vec();
        let shown = |name: &str| WmCommand::FocusWorkspace {
            workspace: name.to_owned(),
        };
        assert!(!commands.contains(&shown("2")), "{commands:?}");
        assert_eq!(commands.last(), Some(&shown("1")), "{commands:?}");
    });
}

/// `2` with the focus is used. `1` was shown by the daemon.
fn restored() -> WmState {
    let mut state = docked_state();
    state.windows.clear();
    state
}

/// The daemon shows `1` on the panel, where nobody uses it. It closes, and is new when it is
/// opened on the monitor.
#[test]
fn a_workspace_the_daemon_showed_is_new_until_somebody_uses_it() {
    for case in [
        "",
        "cut off",
        "used",
        "window",
        "opened while paused",
        "connection lost",
    ] {
        in_virtual_time(async {
            let wm = Wm::default();
            let daemon = remembering(&wm, true).await;
            wm.fake.set_made_up(&["7", "8"]);
            wm.shared.lock().unwrap().appears = Some(restored());
            if case == "cut off" {
                // The restore starts again, and finds what it showed before.
                let (events, mut once) = (wm.clone(), true);
                wm.shared.lock().unwrap().on_execute = Some(Box::new(move |_| {
                    if std::mem::take(&mut once) {
                        events.emit(WmEvent::OutputsChanged);
                    }
                }));
            }
            new_session(&wm, 2, YOUNG, just_started()).await;
            assert_eq!(daemon.recorded("1"), Some(MonitorId::Internal));
            match case {
                "used" => wm.fake.use_workspace("1"),
                "window" => {
                    let mut state = restored();
                    state.windows.push(window("1"));
                    change(&wm, state).await;
                }
                "connection lost" => {
                    wm.fake.close_subscriptions();
                    wm.fake.use_workspace("1");
                    quiet().await;
                    quiet().await;
                }
                _ => {}
            }
            let mut without = restored();
            without.workspaces[0] = workspace("3", PANEL, true, false);
            change(&wm, without.clone()).await;
            let before = wm.commands().len();
            without.workspaces[1].visible = false;
            without.workspaces[1].focused = false;
            without.workspaces.push(workspace("1", DOCK, true, true));
            if case == "opened while paused" {
                pause(&daemon).await;
                change(&wm, without.clone()).await;
                daemon.pause.resume().unwrap();
                quiet().await;
            }
            change(&wm, without).await;
            let commands = wm.commands()[before..].to_vec();
            let placed = commands.contains(&move_ws("1", PANEL));
            let new = ["", "cut off"].contains(&case);
            assert_eq!(placed, new, "{case}: {commands:?}");
        });
    }
}

/// `5` was opened on the panel before the daemon looked. It goes to the monitor, and the panel
/// shows `1` again, which was closed. Nobody uses that either.
#[test]
fn a_workspace_shown_in_place_of_a_moved_one_is_new_until_somebody_uses_it() {
    in_virtual_time(async {
        let wm = Wm::default();
        let _daemon = remembering(&wm, true).await;
        let mut state = with("5", PANEL);
        state.workspaces.retain(|w| w.name != "1");
        for w in &mut state.workspaces {
            (w.visible, w.focused) = (true, w.name == "5");
        }
        let mut after = with("5", DOCK);
        after.workspaces[0] = workspace("1", PANEL, true, false);
        wm.shared.lock().unwrap().appears = Some(after.clone());
        new_session(&wm, 2, YOUNG, state).await;
        let commands = wm.commands();
        assert!(commands.contains(&move_ws("5", DOCK)), "{commands:?}");
        assert!(commands.contains(&WmCommand::FocusWorkspace {
            workspace: "1".to_owned()
        }));
        // Closed behind `3`, and opened on the monitor.
        after.workspaces[0] = workspace("3", PANEL, true, false);
        change(&wm, after.clone()).await;
        after.workspaces.push(workspace("1", DOCK, true, true));
        change(&wm, after).await;
        let commands = wm.commands();
        assert!(commands.contains(&move_ws("1", PANEL)), "{commands:?}");
    });
}

/// The user is at work on the panel already, so `1` is not shown there. It is new when it is
/// opened.
#[test]
fn a_workspace_that_was_not_shown_after_all_is_new() {
    in_virtual_time(async {
        let wm = Wm::default();
        let _daemon = remembering(&wm, true).await;
        let mut state = docked_state();
        state.workspaces[0] = workspace("3", PANEL, true, false);
        state.windows.push(window("3"));
        new_session(&wm, 2, YOUNG, state.clone()).await;
        state.workspaces.push(workspace("1", DOCK, true, true));
        change(&wm, state).await;
        let commands = wm.commands();
        assert!(commands.contains(&move_ws("1", PANEL)), "{commands:?}");
    });
}
