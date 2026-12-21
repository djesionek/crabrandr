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
    backend::{DisplayBackend, fake::FakeDisplay},
    config::RestoreConfig,
    lid::{LidReading, LidState},
    model::{ConnectorName, Layout, MonitorId, Output, ResolvedLayout},
    recovery,
    wm::{
        CommandOutcome, ContainerId, Window, WindowId, WmCommand, WmOutput, WmState,
        WmSubscription, WorkspaceState, X11WindowId,
        fake::{Call, FakeWm},
        persist::SnapshotStore,
    },
};
use tokio::time::Instant;

use super::*;
use crate::{
    daemon::{MatchConfig, MatchLoop, PauseState},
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
    executed: Vec<(Instant, WmCommand)>,
    on_execute: Option<OnExecute>,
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
        let wm = self.clone();
        Box::new(move || Ok(Box::new(wm.clone()) as super::Wm))
    }
}

impl WmIntegration for Wm {
    fn outputs(&mut self) -> Result<Vec<WmOutput>, WmError> {
        self.fake.outputs()
    }

    fn state(&mut self) -> Result<WmState, WmError> {
        self.fake.state()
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
}

impl Daemon {
    /// A docked laptop with profiles for docked and alone, and the daemon's tasks.
    async fn start(wm: ConnectWm) -> Self {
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
        let applies = Applies::start(
            config,
            events.clone(),
            PauseState::in_memory(events.clone()),
        )
        .await;
        let matching = MatchConfig { debounce: DEBOUNCE };
        let (looks, _) = mpsc::unbounded_channel();
        tokio::spawn(
            MatchLoop::new(applies.clone(), events.clone(), matching)
                .observed(Intake::Poll(POLL), looks)
                .run(),
        );
        let config = WmConfig {
            connect: wm,
            state_dir: dir.path().join("state"),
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
        Self {
            applies,
            display,
            dir,
            docked,
            closed,
            lid_closed,
        }
    }

    fn shows(&self, layout: &ResolvedLayout) -> bool {
        recovery::shows(&self.display.backend().query().unwrap(), layout)
    }

    /// The monitor the docked profile's snapshot has workspace `name` on.
    fn recorded(&self, name: &str) -> Option<MonitorId> {
        let stored = SnapshotStore::new(self.dir.path().join("state"))
            .load(&self.docked)
            .unwrap()?;
        stored
            .snapshot
            .workspaces
            .iter()
            .find(|w| w.name == name)
            .map(|w| w.monitor.clone())
    }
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
    let _guard = tracing::subscriber::set_default(subscriber);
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
