//! The seam between core and a window manager (SPEC §3, R-WM-1).
//!
//! A [`WmIntegration`] backend reports what the window manager shows right now
//! ([`WmOutput`]s and a [`WmState`]), delivers [`WmEvent`]s, and executes the
//! [`WmCommand`]s it is handed. It decides nothing: which state is worth keeping and which
//! commands a restore needs are worked out in core, from these types.
//!
//! [`WmState`] is the live state, with workspaces on connectors. [`WmSnapshot`] is what core
//! keeps per profile, with workspaces on monitors, so that a monitor that comes back on a
//! different connector still gets its workspaces (SPEC §7 case 2).
//!
//! [`fake::FakeWm`] is a scriptable backend for tests.

pub mod fake;

use std::sync::mpsc::Receiver;

use crate::model::{ConnectorName, MonitorId};

/// The id the window manager gives a window's container (i3: `con_id`).
///
/// Stable while the window manager runs; it changes when the window manager restarts
/// in place (SPEC §7 case 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContainerId(i64);

impl ContainerId {
    pub fn new(id: i64) -> Self {
        Self(id)
    }

    pub fn get(self) -> i64 {
        self.0
    }
}

/// The X11 window id of a window. Survives a window manager restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct X11WindowId(u32);

impl X11WindowId {
    pub fn new(id: u32) -> Self {
        Self(id)
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

/// Both ids of a window. Windows are matched by container id first and by X11 window id
/// when the container id is gone (R-WM-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId {
    pub container: ContainerId,
    pub x11: X11WindowId,
}

/// A window and the workspace it is on (R-WM-1). Used in both [`WmState`] and
/// [`WmSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub id: WindowId,
    /// The class part of `WM_CLASS`, if the window sets one.
    pub class: Option<String>,
    /// The instance part of `WM_CLASS`, if the window sets one.
    pub instance: Option<String>,
    /// Name of the workspace the window is on.
    pub workspace: String,
}

/// An output as the window manager sees it. The window manager's view can lag behind
/// RandR's; restore waits until the window manager reports the profile's outputs as
/// active (R-WM-3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WmOutput {
    pub name: ConnectorName,
    /// Whether the window manager currently places workspaces on this output.
    pub active: bool,
}

/// A workspace as the window manager reports it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceState {
    pub name: String,
    /// The connector the workspace is on.
    pub output: ConnectorName,
    /// Shown on its output.
    pub visible: bool,
    /// Has the input focus. At most one workspace is focused.
    pub focused: bool,
}

/// What the window manager shows right now: every workspace and every managed window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WmState {
    pub workspaces: Vec<WorkspaceState>,
    pub windows: Vec<Window>,
}

/// A workspace as recorded in a snapshot (R-WM-1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub name: String,
    /// The monitor the workspace was on.
    pub monitor: MonitorId,
    pub visible: bool,
    pub focused: bool,
}

/// The workspace and window arrangement core keeps for a profile (R-WM-1), to restore it
/// when the profile is applied again (R-WM-3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WmSnapshot {
    pub workspaces: Vec<WorkspaceSnapshot>,
    pub windows: Vec<Window>,
}

/// One step for the window manager to carry out. Core has already resolved monitors to
/// connectors and snapshot windows to current containers; the backend translates each
/// command into the window manager's own command language and nothing more.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WmCommand {
    /// Move a workspace to an output.
    MoveWorkspaceToOutput {
        workspace: String,
        output: ConnectorName,
    },
    /// Move a window to a workspace.
    MoveWindowToWorkspace {
        window: ContainerId,
        workspace: String,
    },
    /// Show a workspace on its output and give it the focus (i3: `workspace <name>`).
    FocusWorkspace { workspace: String },
}

/// The result of one [`WmCommand`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    Succeeded,
    /// The window manager refused or could not carry out the command, for example because
    /// the window closed in the meantime. `reason` is the window manager's message.
    Failed {
        reason: String,
    },
}

/// A change the window manager announced. Events say what kind of state changed, not the
/// new state: query [`WmIntegration::state`] or [`WmIntegration::outputs`] for that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WmEvent {
    /// A workspace was created, emptied, renamed, moved, shown or focused.
    WorkspacesChanged,
    /// A window was opened, closed or moved.
    WindowsChanged,
    /// The window manager's view of the outputs changed.
    OutputsChanged,
    /// The window manager is restarting in place; container ids will change (SPEC §7
    /// case 8).
    Restarting,
    /// The window manager is exiting.
    Exiting,
    /// Events may have been missed, for example after a reconnect: query the state again.
    Resync,
}

/// Why the window manager could not be queried or commanded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WmError {
    /// No window manager to talk to. R-WM is skipped and everything else goes on (R-WM-6).
    #[error("window manager is not running")]
    NotRunning,
    /// The connection broke or timed out.
    #[error("lost connection to the window manager: {0}")]
    Connection(String),
    /// The window manager sent something the backend could not understand.
    #[error("unexpected reply from the window manager: {0}")]
    Protocol(String),
}

/// A window manager backend: it reports state, delivers events and executes commands.
pub trait WmIntegration {
    /// The outputs the window manager currently knows.
    fn outputs(&self) -> Result<Vec<WmOutput>, WmError>;

    /// Every workspace and every managed window, as of now.
    fn state(&self) -> Result<WmState, WmError>;

    /// Executes `commands` in order. Every command is attempted, also after one failed;
    /// the result has one [`CommandOutcome`] per command, in the same order. `Err` means
    /// the window manager could not be reached, and says nothing about which commands ran.
    fn execute(&mut self, commands: &[WmCommand]) -> Result<Vec<CommandOutcome>, WmError>;

    /// Starts delivering events. The subscription owns its connection and thread; a lost
    /// connection arrives as an `Err` item, and the channel closes when delivery ends.
    fn subscribe(&self) -> Result<Receiver<Result<WmEvent, WmError>>, WmError>;
}
