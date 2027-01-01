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
pub mod persist;
pub mod places;
pub mod restore;
#[cfg(test)]
mod simulated;
pub mod snapshot;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::mpsc::{Receiver, RecvError, RecvTimeoutError, TryRecvError};
use std::time::Duration;

use crate::model::{ConnectorName, MonitorId};

/// The id the window manager gives a window's container (i3: `con_id`). Commands name
/// windows by it.
///
/// It changes when the window manager restarts in place (SPEC §7 case 8), and the window
/// manager can give the id of a closed window's container to a new one. It therefore does
/// not identify a window from a snapshot (R-WM-4).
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

/// The X11 window id of a window. Survives a window manager restart, and no two live
/// windows share one: windows are matched by it (R-WM-4).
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

/// Both ids of a window. Windows are matched by X11 window id, with the window class
/// checked against a reused id; commands name the window by its current container id
/// (R-WM-4).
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

/// The monitor a workspace that does not exist at the moment was on last (R-WM-8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePlace {
    pub name: String,
    pub monitor: MonitorId,
}

/// The workspace and window arrangement core keeps for a profile (R-WM-1), to restore it
/// when the profile is applied again (R-WM-3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WmSnapshot {
    pub workspaces: Vec<WorkspaceSnapshot>,
    pub windows: Vec<Window>,
    /// The workspaces that were there once and are not now, the one that went last at the
    /// end (R-WM-8). None of them is in `workspaces`.
    pub gone: Vec<WorkspacePlace>,
}

/// A window manager process. One that restarts in place stays equal to itself, one started
/// anew differs, also when it gets the process id of an earlier one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WmProcess {
    pub id: u32,
    /// When it started, in the system's own unit counted from the boot; `None` where that
    /// cannot be told.
    pub started: Option<u64>,
}

/// One step for the window manager to carry out. Core has already resolved monitors to
/// connectors and snapshot windows to current containers; the backend translates each
/// command into the window manager's own command language and nothing more.
///
/// Executing a command may change which workspaces are visible and which one is focused,
/// beyond what the command names. In i3, for example, moving a workspace to an output acts
/// on the focused workspace, so the backend focuses that workspace first. A plan that
/// cares what ends up visible and focused therefore ends with [`WmCommand::FocusWorkspace`]
/// and [`WmCommand::FocusOutput`] commands.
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
    /// Give the focus to the workspace visible on an output (i3: `focus output <name>`).
    FocusOutput { output: ConnectorName },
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
    /// A workspace was created, emptied, shown or focused.
    WorkspacesChanged,
    /// A workspace was moved to another output or renamed by a command. A move of one that
    /// the configuration assigns ([`WmIntegration::assigned_workspaces`]) is a
    /// [`WorkspacesChanged`](Self::WorkspacesChanged): the window manager may have made it.
    WorkspacesArranged,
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
    /// The mark asked for with [`WmIntegration::barrier`], with its token: every event the
    /// window manager sent before the call has been delivered.
    Barrier(u64),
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

/// An open event subscription: the receiving end of the channel, plus whatever the backend
/// needs to keep delivering, such as its connection and forwarding thread.
///
/// Dropping the subscription drops the receiver first and then the backend's guard, so the
/// guard's `Drop` can stop the thread and close the connection.
pub struct WmSubscription {
    // Field order is drop order: the receiver goes before the guard.
    receiver: Receiver<Result<WmEvent, WmError>>,
    guard: Box<dyn Send>,
}

impl WmSubscription {
    /// Wraps `receiver`, keeping `guard` alive until the subscription is dropped. Dropping
    /// `guard` must end delivery and close the channel, also while `receiver` is still read
    /// ([`into_parts`](Self::into_parts)).
    pub fn new(receiver: Receiver<Result<WmEvent, WmError>>, guard: impl Send + 'static) -> Self {
        Self {
            receiver,
            guard: Box::new(guard),
        }
    }

    /// Splits it, so that one thread can block on the receiver while another holds the
    /// guard: dropping the guard ends delivery, the channel closes, and the blocked thread
    /// wakes. Dropping the guard may wait for the backend's threads.
    pub fn into_parts(self) -> (Receiver<Result<WmEvent, WmError>>, Box<dyn Send>) {
        (self.receiver, self.guard)
    }

    /// The channel the events arrive on, for iterating or selecting.
    pub fn receiver(&self) -> &Receiver<Result<WmEvent, WmError>> {
        &self.receiver
    }

    /// Waits for the next item. `Err(RecvError)` means delivery has ended.
    pub fn recv(&self) -> Result<Result<WmEvent, WmError>, RecvError> {
        self.receiver.recv()
    }

    /// The next item if one is waiting.
    pub fn try_recv(&self) -> Result<Result<WmEvent, WmError>, TryRecvError> {
        self.receiver.try_recv()
    }

    /// Waits at most `timeout` for the next item.
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Result<WmEvent, WmError>, RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }
}

impl fmt::Debug for WmSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WmSubscription")
            .field("receiver", &self.receiver)
            .finish_non_exhaustive()
    }
}

/// See [`WmIntegration::unused`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unused {
    /// There all the time.
    pub open: BTreeSet<String>,
    /// Closed without having been used. One of that name that is there now is another one.
    pub closed: BTreeSet<String>,
}

/// A window manager backend: it reports state, delivers events and executes commands.
///
/// Queries take `&mut self` because a backend talks to the window manager over one
/// connection that it may have to reopen.
pub trait WmIntegration {
    /// The outputs the window manager currently knows.
    fn outputs(&mut self) -> Result<Vec<WmOutput>, WmError>;

    /// Every workspace and every managed window, as of now.
    fn state(&mut self) -> Result<WmState, WmError>;

    /// Executes `commands` in order. Every command is attempted, also after one failed;
    /// the result has one [`CommandOutcome`] per command, in the same order. `Err` means
    /// the window manager could not be reached, and says nothing about which commands ran.
    fn execute(&mut self, commands: &[WmCommand]) -> Result<Vec<CommandOutcome>, WmError>;

    /// Asks the window manager to announce [`WmEvent::Barrier`] with the returned token on
    /// every subscription, after the events it has sent so far. The snapshot tracker needs
    /// it: see [`SnapshotTracker`](snapshot::SnapshotTracker#reading-the-state).
    fn barrier(&mut self) -> Result<u64, WmError>;

    /// The window manager process that answered the last call, `None` when it cannot be
    /// told. A restart in place keeps it, a window manager started anew has another one.
    fn process(&mut self) -> Result<Option<WmProcess>, WmError>;

    /// How long ago that process started, `None` when it cannot be told.
    fn age(&mut self) -> Result<Option<Duration>, WmError>;

    /// The names of the workspaces that the user's configuration of the window manager
    /// assigns to an output (i3: `workspace <name> output <output>`), as written there.
    /// See [`places::is_assigned`] for what a name covers.
    fn assigned_workspaces(&mut self) -> Result<Vec<String>, WmError>;

    /// The names of the workspaces that the window manager made by itself at its start or for
    /// outputs that came since, for `outputs` outputs, except those somebody may have chosen
    /// or changed since [`subscribe`](Self::subscribe) was called last. The workspaces need
    /// not exist. A name is given only if it is known to be one of those; empty when that
    /// cannot be told.
    fn made_up_workspaces(&mut self, _outputs: usize) -> Result<Vec<String>, WmError> {
        Ok(Vec::new())
    }

    /// From now on also follows whether anybody uses the workspaces `names`, for
    /// [`unused`](Self::unused). They need not exist yet:
    /// what the commands of this connection do to them does not count.
    fn watch_unused(&mut self, _names: &[String]) {}

    /// Those of the [watched](Self::watch_unused) workspaces that nobody has used: none had a
    /// window or was focused, moved or renamed by somebody. One that is not listed was used,
    /// or that cannot be told.
    fn unused(&mut self) -> Unused {
        Unused::default()
    }

    /// Starts delivering events. The subscription owns its connection and thread and stops
    /// them when dropped; a lost connection arrives as an `Err` item, and the channel
    /// closes when delivery ends.
    fn subscribe(&self) -> Result<WmSubscription, WmError>;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn subscription_delivers_from_its_receiver() {
        let (sender, receiver) = mpsc::channel();
        let subscription = WmSubscription::new(receiver, ());
        sender.send(Ok(WmEvent::WindowsChanged)).unwrap();
        sender.send(Err(WmError::NotRunning)).unwrap();
        sender.send(Ok(WmEvent::Resync)).unwrap();

        assert_eq!(subscription.recv().unwrap(), Ok(WmEvent::WindowsChanged));
        assert_eq!(subscription.try_recv().unwrap(), Err(WmError::NotRunning));
        assert_eq!(
            subscription.recv_timeout(Duration::ZERO).unwrap(),
            Ok(WmEvent::Resync)
        );
        assert_eq!(subscription.try_recv(), Err(TryRecvError::Empty));
        drop(sender);
        assert_eq!(subscription.recv(), Err(RecvError));
    }

    #[test]
    fn dropping_the_subscription_drops_receiver_then_guard() {
        // The guard stands in for a backend's forwarding thread: when it is dropped, the
        // receiver must already be gone, so the thread's next send fails.
        struct Guard {
            sender: mpsc::Sender<Result<WmEvent, WmError>>,
            dropped: Arc<AtomicBool>,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                assert!(self.sender.send(Ok(WmEvent::Resync)).is_err());
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        let (sender, receiver) = mpsc::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = Guard {
            sender,
            dropped: dropped.clone(),
        };
        let subscription = WmSubscription::new(receiver, guard);
        assert!(!dropped.load(Ordering::SeqCst));
        drop(subscription);
        assert!(dropped.load(Ordering::SeqCst));
    }
}
