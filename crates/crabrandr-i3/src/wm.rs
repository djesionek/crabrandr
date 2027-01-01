//! [`WmIntegration`] for i3, on top of [`Client`] and [`Subscription`].

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crabrandr_core::model::ConnectorName;
use crabrandr_core::wm::{
    CommandOutcome, ContainerId, Unused, Window, WindowId, WmCommand, WmError, WmEvent,
    WmIntegration, WmOutput, WmProcess, WmState, WmSubscription, WorkspaceState, X11WindowId,
    places,
};

use crate::{
    Client, Error, Event, EventKind, Node, Subscription, assignments,
    made_up::{self, Chosen},
    process,
    subscription::Stopper,
};

/// What a tick payload of this crate starts with; the process id keeps the ticks of other
/// programs, another crabrandr included, apart.
const BARRIER_PREFIX: &str = "crabrandr-barrier";

/// The next barrier's token, unique within the process.
static BARRIERS: AtomicU64 = AtomicU64::new(0);

fn barrier_payload(token: u64) -> String {
    format!("{BARRIER_PREFIX}:{}:{token}", std::process::id())
}

/// The token of a tick this process sent as a barrier.
fn barrier_token(payload: &str) -> Option<u64> {
    let rest = payload.strip_prefix(BARRIER_PREFIX)?.strip_prefix(':')?;
    let (process, token) = rest.split_once(':')?;
    (process.parse() == Ok(std::process::id()))
        .then(|| token.parse().ok())
        .flatten()
}

/// i3 behind the window manager seam of the core.
#[derive(Debug)]
pub struct I3Wm {
    client: Client,
    /// The socket to subscribe on; `None` looks it up again, as [`Client::connect`] does.
    socket: Option<PathBuf>,
    /// Followed by the last subscription; `None` before there is one.
    chosen: Mutex<Option<Shared>>,
}

type Shared = Arc<Mutex<Chosen>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl I3Wm {
    /// Connects to the socket found by [`socket_path`](crate::socket_path).
    pub fn connect() -> Result<Self, WmError> {
        Ok(Self {
            client: Client::connect().map_err(wm_error)?,
            socket: None,
            chosen: Mutex::default(),
        })
    }

    /// Connects to a specific socket.
    pub fn connect_to(path: impl Into<PathBuf>) -> Result<Self, WmError> {
        let path = path.into();
        Ok(Self {
            client: Client::connect_to(&path).map_err(wm_error)?,
            socket: Some(path),
            chosen: Mutex::default(),
        })
    }
}

fn wm_error(error: Error) -> WmError {
    match error {
        Error::NoSocketPath => WmError::NotRunning,
        Error::Io(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            WmError::NotRunning
        }
        Error::Io(_) | Error::Timeout => WmError::Connection(error.to_string()),
        Error::Protocol(_) | Error::Parse(_) | Error::Rejected(_) => {
            WmError::Protocol(error.to_string())
        }
    }
}

/// Every workspace of the tree. The tree holds what `GET_WORKSPACES` reports: the output a
/// workspace is under, whether it is the one its output shows (first in the focus order of
/// its parent) and whether the input focus is inside it. Taking all of it from one reply is
/// what keeps workspaces and windows from describing two different moments. The internal
/// `__i3` output and its workspaces are left out, as `GET_WORKSPACES` leaves them out.
fn workspaces(root: &Node) -> Vec<WorkspaceState> {
    let mut out = Vec::new();
    collect_workspaces(root, None, None, &mut out);
    out
}

fn collect_workspaces(
    node: &Node,
    output: Option<&str>,
    parent: Option<&Node>,
    out: &mut Vec<WorkspaceState>,
) {
    let output = if node.kind == "output" {
        node.name.as_deref()
    } else {
        output
    };
    if node.kind == "workspace" {
        if let (Some(name), Some(output)) = (node.name.as_deref(), output)
            && !name.starts_with("__i3")
        {
            out.push(WorkspaceState {
                name: name.to_owned(),
                output: ConnectorName::new(output),
                visible: parent.is_some_and(|p| p.focus.first() == Some(&node.id)),
                focused: node.descendants().iter().any(|n| n.focused),
            });
        }
        return;
    }
    for child in &node.nodes {
        collect_workspaces(child, output, Some(node), out);
    }
}

/// Every window of the tree with the workspace it is on. Containers without an X11 window
/// (splits, workspaces) and windows outside a workspace (bars) are left out, and so are
/// the internal `__i3` workspaces such as the scratchpad.
fn windows(root: &Node) -> Vec<Window> {
    let mut out = Vec::new();
    collect_windows(root, None, &mut out);
    out
}

fn collect_windows(node: &Node, workspace: Option<&str>, out: &mut Vec<Window>) {
    let workspace = if node.kind == "workspace" {
        node.name.as_deref()
    } else {
        workspace
    };
    if let (Some(x11), Some(workspace)) = (node.window, workspace)
        && !workspace.starts_with("__i3")
    {
        let properties = node.window_properties.as_ref();
        out.push(Window {
            id: WindowId {
                container: ContainerId::new(node.id),
                x11: X11WindowId::new(x11),
            },
            class: properties.and_then(|p| p.class.clone()),
            instance: properties.and_then(|p| p.instance.clone()),
            workspace: workspace.to_owned(),
        });
    }
    for child in node.nodes.iter().chain(&node.floating_nodes) {
        collect_windows(child, workspace, out);
    }
}

/// An i3 quoted string: `"` and `\` are escaped, everything else is literal.
fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Shows and focuses a workspace. `--no-auto-back-and-forth` keeps i3 from jumping to the
/// previous workspace when the target is already focused and `workspace_auto_back_and_forth`
/// is on. A workspace that does not exist is created (empty); the planner only names
/// workspaces that exist.
fn focus_workspace(workspace: &str) -> String {
    format!("workspace --no-auto-back-and-forth {}", quote(workspace))
}

impl I3Wm {
    /// Runs one i3 command string and folds its per-command results into one outcome.
    fn run(&mut self, command: &str) -> Result<CommandOutcome, WmError> {
        let results = self.client.run_command(command).map_err(wm_error)?;
        if results.is_empty() {
            return Ok(CommandOutcome::Failed {
                reason: "i3 returned no result".into(),
            });
        }
        let reasons: Vec<&str> = results
            .iter()
            .filter(|r| !r.success)
            .map(|r| r.error.as_deref().unwrap_or("i3 reported a failure"))
            .collect();
        Ok(if reasons.is_empty() {
            CommandOutcome::Succeeded
        } else {
            CommandOutcome::Failed {
                reason: reasons.join("; "),
            }
        })
    }

    fn execute_one(&mut self, command: &WmCommand) -> Result<CommandOutcome, WmError> {
        match command {
            WmCommand::MoveWorkspaceToOutput { workspace, output } => {
                // `move workspace to output` acts on the focused workspace, so focus the
                // target first, and do not move whatever else has the focus if that fails.
                let focused = self.run(&focus_workspace(workspace))?;
                if focused != CommandOutcome::Succeeded {
                    return Ok(focused);
                }
                self.run(&format!(
                    "move workspace to output {}",
                    quote(output.as_str())
                ))
            }
            WmCommand::MoveWindowToWorkspace { window, workspace } => self.run(&format!(
                "[con_id=\"{}\"] move container to workspace {}",
                window.get(),
                quote(workspace)
            )),
            WmCommand::FocusWorkspace { workspace } => self.run(&focus_workspace(workspace)),
            WmCommand::FocusOutput { output } => {
                self.run(&format!("focus output {}", quote(output.as_str())))
            }
        }
    }
}

impl WmIntegration for I3Wm {
    /// `GET_OUTPUTS`: the tree does not say whether an output is active. This is a separate
    /// request from [`state`](Self::state), so the two can differ by an event in between;
    /// callers re-query on events.
    fn outputs(&mut self) -> Result<Vec<WmOutput>, WmError> {
        let outputs = self.client.get_outputs().map_err(wm_error)?;
        Ok(outputs
            .into_iter()
            .map(|o| WmOutput {
                name: ConnectorName::new(o.name),
                active: o.active,
            })
            .collect())
    }

    fn state(&mut self) -> Result<WmState, WmError> {
        // One `GET_TREE` reply for both parts, so they describe the same moment.
        let chosen = lock(&self.chosen).clone();
        if let Some(chosen) = &chosen {
            lock(chosen).reads();
        }
        let tree = self.client.get_tree().map_err(wm_error)?;
        let windows = windows(&tree);
        if let Some(chosen) = &chosen {
            lock(chosen).have_windows(windows.iter().map(|w| w.workspace.as_str()));
        }
        Ok(WmState {
            workspaces: workspaces(&tree),
            windows,
        })
    }

    /// Focusing a workspace that does not exist creates it in i3, so a command naming a
    /// missing workspace leaves an empty one behind; the planner only names workspaces
    /// that exist. A command i3 refuses is reported, not retried.
    fn execute(&mut self, commands: &[WmCommand]) -> Result<Vec<CommandOutcome>, WmError> {
        if let Some(chosen) = &*lock(&self.chosen) {
            lock(chosen).run(commands);
        }
        commands.iter().map(|c| self.execute_one(c)).collect()
    }

    fn barrier(&mut self) -> Result<u64, WmError> {
        let token = BARRIERS.fetch_add(1, Ordering::Relaxed);
        self.client
            .send_tick(&barrier_payload(token))
            .map_err(wm_error)?;
        Ok(token)
    }

    /// The peer of the IPC socket. i3 restarts in place by executing itself again, which
    /// keeps the process id.
    fn process(&mut self) -> Result<Option<WmProcess>, WmError> {
        Ok(self.client.peer_pid().map(|id| WmProcess {
            id,
            started: process::started(id),
        }))
    }

    fn age(&mut self) -> Result<Option<Duration>, WmError> {
        Ok(self.client.peer_pid().and_then(process::age))
    }

    fn assigned_workspaces(&mut self) -> Result<Vec<String>, WmError> {
        let config = self.client.get_config().map_err(wm_error)?;
        Ok(assignments::assigned_workspaces(&config))
    }

    fn made_up_workspaces(&mut self, outputs: usize) -> Result<Vec<String>, WmError> {
        let config = self.client.get_config().map_err(wm_error)?;
        let names = made_up::first_names(&config, outputs);
        Ok(match &*lock(&self.chosen) {
            Some(chosen) => lock(chosen).unchosen(names),
            None => Vec::new(),
        })
    }

    fn watch_unused(&mut self, names: &[String]) {
        if let Some(chosen) = &*lock(&self.chosen) {
            lock(chosen).watch(names);
        }
    }

    fn unused(&mut self) -> Unused {
        let chosen = &*lock(&self.chosen);
        chosen
            .as_ref()
            .map(|c| lock(c).unused())
            .unwrap_or_default()
    }

    fn subscribe(&self) -> Result<WmSubscription, WmError> {
        let kinds = [
            EventKind::Workspace,
            EventKind::Output,
            EventKind::Window,
            EventKind::Shutdown,
            EventKind::Tick,
        ];
        let subscription = match &self.socket {
            Some(path) => Subscription::subscribe_at(path, &kinds),
            None => Subscription::subscribe(&kinds),
        }
        .map_err(wm_error)?;
        let (sender, receiver) = mpsc::channel();
        let chosen = Shared::default();
        let guard = Forwarder::start(subscription, sender, self.socket.clone(), chosen.clone())
            .map_err(|e| wm_error(e.into()))?;
        *lock(&self.chosen) = Some(chosen);
        Ok(WmSubscription::new(receiver, guard))
    }
}

/// The workspaces that the configuration assigns to an output, for the events. Kept until
/// the configuration may have changed.
struct Assigned {
    /// As in [`I3Wm`].
    socket: Option<PathBuf>,
    names: Option<Vec<String>>,
}

impl Assigned {
    /// Whether `name` is one of them. i3 moves such a workspace itself, when its output
    /// appears. `false` if it cannot be told.
    fn covers(&mut self, name: &str) -> bool {
        if self.names.is_none() {
            let config = match &self.socket {
                Some(path) => Client::connect_to(path),
                None => Client::connect(),
            }
            .and_then(|mut client| client.get_config());
            self.names = config.ok().map(|c| assignments::assigned_workspaces(&c));
        }
        self.names
            .as_ref()
            .is_some_and(|names| places::is_assigned(names, name))
    }

    /// Forgets them if `event` says that i3 read its configuration again or was away.
    fn hear(&mut self, event: &Event) {
        if matches!(event, Event::Reconnected)
            || matches!(event, Event::Workspace { change, .. } if change == "reload")
        {
            self.names = None;
        }
    }
}

/// Translates an i3 event; `None` for events the seam has no use for.
fn translate(event: Event, assigned: &mut Assigned) -> Option<WmEvent> {
    assigned.hear(&event);
    match event {
        Event::Workspace {
            change,
            current: Some(workspace),
            ..
        } if change == "move"
            && workspace
                .name
                .as_deref()
                .is_some_and(|name| assigned.covers(name)) =>
        {
            Some(WmEvent::WorkspacesChanged)
        }
        Event::Workspace { change, .. } => Some(match change.as_str() {
            "move" | "rename" => WmEvent::WorkspacesArranged,
            _ => WmEvent::WorkspacesChanged,
        }),
        Event::Output { .. } => Some(WmEvent::OutputsChanged),
        Event::Window { change, .. } => {
            matches!(change.as_str(), "new" | "close" | "move").then_some(WmEvent::WindowsChanged)
        }
        Event::Shutdown { change } => Some(match change.as_str() {
            "restart" => WmEvent::Restarting,
            "exit" => WmEvent::Exiting,
            _ => WmEvent::Resync,
        }),
        Event::Tick { payload } => barrier_token(&payload).map(WmEvent::Barrier),
        Event::Reconnected | Event::Unparsed { .. } => Some(WmEvent::Resync),
        Event::Other { .. } => None,
    }
}

/// Owns the i3 [`Subscription`] on a thread that forwards its events. Dropping it stops
/// the thread, which drops the subscription and with it i3 connection and reader thread.
struct Forwarder {
    stopper: Stopper,
    handle: Option<JoinHandle<()>>,
}

impl Forwarder {
    fn start(
        subscription: Subscription,
        sender: Sender<Result<WmEvent, WmError>>,
        socket: Option<PathBuf>,
        chosen: Shared,
    ) -> std::io::Result<Self> {
        let stopper = subscription.stopper();
        // The thread blocks on the channel; it wakes when an event comes or when the
        // stopper ends the subscription's thread, which disconnects the channel.
        let handle = thread::Builder::new()
            .name("crabrandr-i3-forward".into())
            .spawn(move || {
                let mut assigned = Assigned {
                    socket,
                    names: None,
                };
                while let Ok(event) = subscription.events().recv() {
                    lock(&chosen).hear(&event);
                    let event = translate(event, &mut assigned);
                    if matches!(event, Some(WmEvent::Barrier(_))) {
                        lock(&chosen).caught_up();
                    }
                    if let Some(event) = event
                        && sender.send(Ok(event)).is_err()
                    {
                        return;
                    }
                }
            })?;
        Ok(Self {
            stopper,
            handle: Some(handle),
        })
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.stopper.stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
