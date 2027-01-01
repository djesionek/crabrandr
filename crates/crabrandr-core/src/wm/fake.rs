//! A scriptable [`WmIntegration`] for tests of everything that drives a window manager.
//!
//! The fake does not imitate a window manager: executing a command records it and
//! changes no state. A test sets the outputs and state the fake reports, scripts failures,
//! and emits events. Clones share one fake, so a test keeps a clone while the code under
//! test owns another.
//!
//! ```
//! use crabrandr_core::model::ConnectorName;
//! use crabrandr_core::wm::fake::{Call, FakeWm};
//! use crabrandr_core::wm::{CommandOutcome, WmCommand, WmError, WmEvent, WmIntegration};
//!
//! let fake = FakeWm::new();
//! let mut backend = fake.clone();
//! let events = backend.subscribe().unwrap();
//!
//! let focus = WmCommand::FocusOutput { output: ConnectorName::new("DP-2") };
//! fake.fail_command(focus.clone(), "no such output");
//! assert_eq!(
//!     backend.execute(&[focus.clone()]).unwrap(),
//!     [CommandOutcome::Failed { reason: "no such output".into() }],
//! );
//! assert_eq!(fake.executed(), [focus]);
//!
//! fake.emit(Ok(WmEvent::WindowsChanged));
//! assert_eq!(events.recv().unwrap(), Ok(WmEvent::WindowsChanged));
//!
//! fake.fail_next(Call::State, WmError::NotRunning);
//! assert_eq!(backend.state(), Err(WmError::NotRunning));
//!
//! drop(events);
//! assert_eq!(fake.subscriber_count(), 0);
//! ```

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use super::{
    CommandOutcome, Unused, WmCommand, WmError, WmEvent, WmIntegration, WmOutput, WmProcess,
    WmState, WmSubscription,
};

/// A [`WmIntegration`] method, to script a failure for with [`FakeWm::fail_next`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Call {
    Outputs,
    State,
    Execute,
    Barrier,
    Subscribe,
}

/// A scriptable window manager backend. See the [module documentation](self).
#[derive(Debug, Clone, Default)]
pub struct FakeWm {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug, Default)]
struct Inner {
    process: Option<WmProcess>,
    age: Option<Duration>,
    assigned: Vec<String>,
    made_up: Vec<String>,
    watched: Vec<String>,
    unused: Unused,
    /// The watched ones that were there.
    shown: BTreeSet<String>,
    outputs: Vec<WmOutput>,
    state: WmState,
    failures: HashMap<Call, VecDeque<WmError>>,
    command_failures: HashMap<WmCommand, String>,
    executed: Vec<WmCommand>,
    subscribers: Vec<(u64, Sender<Result<WmEvent, WmError>>)>,
    next_subscriber: u64,
    next_barrier: u64,
}

/// The guard of a fake subscription: forgets the subscription when it is dropped, as a real
/// backend stops its thread.
struct Unsubscribe {
    inner: Weak<Mutex<Inner>>,
    id: u64,
}

impl Drop for Unsubscribe {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            lock(&inner).subscribers.retain(|(id, _)| *id != self.id);
        }
    }
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    // A panicking test thread must not hide the fake's state from the others.
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeWm {
    /// A fake with no outputs, an empty state and nothing scripted.
    pub fn new() -> Self {
        Self::default()
    }

    /// A fake that reports `outputs` and `state`.
    pub fn with_state(outputs: Vec<WmOutput>, state: WmState) -> Self {
        let fake = Self::new();
        fake.set_outputs(outputs);
        fake.set_state(state);
        fake
    }

    /// Sets what [`WmIntegration::outputs`] reports from now on.
    pub fn set_outputs(&self, outputs: Vec<WmOutput>) {
        self.lock().outputs = outputs;
    }

    /// Sets what [`WmIntegration::state`] reports from now on.
    pub fn set_state(&self, state: WmState) {
        self.lock().state = state;
    }

    /// Sets what [`WmIntegration::process`] reports from now on; `None` until then.
    pub fn set_process(&self, process: Option<u32>) {
        self.lock().process = process.map(|id| WmProcess {
            id,
            started: Some(u64::from(id)),
        });
    }

    /// Sets what [`WmIntegration::age`] reports from now on; `None` until then.
    pub fn set_age(&self, age: Option<Duration>) {
        self.lock().age = age;
    }

    /// Sets what [`WmIntegration::assigned_workspaces`] reports from now on.
    pub fn set_assigned(&self, names: &[&str]) {
        self.lock().assigned = names.iter().map(|name| (*name).to_owned()).collect();
    }

    /// Sets what [`WmIntegration::made_up_workspaces`] reports from now on.
    pub fn set_made_up(&self, names: &[&str]) {
        self.lock().made_up = names.iter().map(|name| (*name).to_owned()).collect();
    }

    /// Somebody uses the workspace `name`, as [`WmIntegration::unused`] tells from now on. It
    /// notices by itself which ones have a window or the focus, or are gone.
    pub fn use_workspace(&self, name: &str) {
        self.lock().unused.open.remove(name);
    }

    /// Makes the next call of `call` return `error`. Queued errors are returned one per
    /// call, in order; after that the call succeeds again.
    pub fn fail_next(&self, call: Call, error: WmError) {
        self.lock()
            .failures
            .entry(call)
            .or_default()
            .push_back(error);
    }

    /// Makes every execution of `command` report [`CommandOutcome::Failed`] with `reason`,
    /// until [`FakeWm::clear_command_failures`].
    pub fn fail_command(&self, command: WmCommand, reason: impl Into<String>) {
        self.lock().command_failures.insert(command, reason.into());
    }

    /// Lets every command succeed again.
    pub fn clear_command_failures(&self) {
        self.lock().command_failures.clear();
    }

    /// Every command executed so far, in order, including those that failed. A call to
    /// [`WmIntegration::execute`] that returned `Err` executed nothing.
    pub fn executed(&self) -> Vec<WmCommand> {
        self.lock().executed.clone()
    }

    /// Sends `item` to every open subscription.
    pub fn emit(&self, item: Result<WmEvent, WmError>) {
        for (_, subscriber) in &self.lock().subscribers {
            // The receiver lives as long as the guard that would have removed this entry.
            let _ = subscriber.send(item.clone());
        }
    }

    /// Ends every subscription, as when the backend's event thread stops: their channels
    /// close once the events already sent are received.
    pub fn close_subscriptions(&self) {
        self.lock().subscribers.clear();
    }

    /// How many subscriptions are open: neither dropped nor ended by
    /// [`FakeWm::close_subscriptions`].
    pub fn subscriber_count(&self) -> usize {
        self.lock().subscribers.len()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }
}

impl Inner {
    fn scripted_failure(&mut self, call: Call) -> Result<(), WmError> {
        match self.failures.get_mut(&call).and_then(VecDeque::pop_front) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl WmIntegration for FakeWm {
    fn outputs(&mut self) -> Result<Vec<WmOutput>, WmError> {
        let mut inner = self.lock();
        inner.scripted_failure(Call::Outputs)?;
        Ok(inner.outputs.clone())
    }

    fn state(&mut self) -> Result<WmState, WmError> {
        let mut inner = self.lock();
        inner.scripted_failure(Call::State)?;
        Ok(inner.state.clone())
    }

    fn execute(&mut self, commands: &[WmCommand]) -> Result<Vec<CommandOutcome>, WmError> {
        let mut inner = self.lock();
        inner.scripted_failure(Call::Execute)?;
        inner.executed.extend_from_slice(commands);
        Ok(commands
            .iter()
            .map(|command| match inner.command_failures.get(command) {
                Some(reason) => CommandOutcome::Failed {
                    reason: reason.clone(),
                },
                None => CommandOutcome::Succeeded,
            })
            .collect())
    }

    fn barrier(&mut self) -> Result<u64, WmError> {
        let token = {
            let mut inner = self.lock();
            inner.scripted_failure(Call::Barrier)?;
            inner.next_barrier += 1;
            inner.next_barrier
        };
        self.emit(Ok(WmEvent::Barrier(token)));
        Ok(token)
    }

    fn process(&mut self) -> Result<Option<WmProcess>, WmError> {
        Ok(self.lock().process)
    }

    fn age(&mut self) -> Result<Option<Duration>, WmError> {
        Ok(self.lock().age)
    }

    fn assigned_workspaces(&mut self) -> Result<Vec<String>, WmError> {
        Ok(self.lock().assigned.clone())
    }

    fn made_up_workspaces(&mut self, _outputs: usize) -> Result<Vec<String>, WmError> {
        Ok(self.lock().made_up.clone())
    }

    fn watch_unused(&mut self, names: &[String]) {
        let mut inner = self.lock();
        inner.unused.closed.retain(|name| !names.contains(name));
        inner.watched.extend_from_slice(names);
    }

    fn unused(&mut self) -> Unused {
        let inner = &mut *self.lock();
        // From the first look on that they are there.
        inner.unused.open.extend(inner.watched.drain(..));
        let Unused { open, closed } = &mut inner.unused;
        let state = &inner.state;
        open.retain(|name| {
            let Some(there) = state.workspaces.iter().find(|w| w.name == *name) else {
                let closes = inner.shown.remove(name);
                if closes {
                    closed.insert(name.clone());
                }
                return !closes;
            };
            inner.shown.insert(name.clone());
            !there.focused && state.windows.iter().all(|w| w.workspace != *name)
        });
        inner.unused.clone()
    }

    fn subscribe(&self) -> Result<WmSubscription, WmError> {
        let mut inner = self.lock();
        inner.scripted_failure(Call::Subscribe)?;
        let (sender, receiver) = mpsc::channel();
        let id = inner.next_subscriber;
        inner.next_subscriber += 1;
        inner.subscribers.push((id, sender));
        let guard = Unsubscribe {
            inner: Arc::downgrade(&self.inner),
            id,
        };
        Ok(WmSubscription::new(receiver, guard))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ConnectorName, MonitorId};
    use crate::wm::{
        ContainerId, Window, WindowId, WmSnapshot, WorkspaceSnapshot, WorkspaceState, X11WindowId,
    };

    fn output(name: &str, active: bool) -> WmOutput {
        WmOutput {
            name: ConnectorName::new(name),
            active,
        }
    }

    fn window(container: i64, x11: u32, workspace: &str) -> Window {
        Window {
            id: WindowId {
                container: ContainerId::new(container),
                x11: X11WindowId::new(x11),
            },
            class: Some("Firefox".into()),
            instance: Some("Navigator".into()),
            workspace: workspace.into(),
        }
    }

    fn sample_state() -> WmState {
        WmState {
            workspaces: vec![
                WorkspaceState {
                    name: "1".into(),
                    output: ConnectorName::new("eDP-1"),
                    visible: true,
                    focused: false,
                },
                WorkspaceState {
                    name: "2: web".into(),
                    output: ConnectorName::new("DP-2"),
                    visible: true,
                    focused: true,
                },
            ],
            windows: vec![window(94_178_432_112_640, 0x0140_0003, "2: web")],
        }
    }

    fn move_window() -> WmCommand {
        WmCommand::MoveWindowToWorkspace {
            window: ContainerId::new(94_178_432_112_640),
            workspace: "1".into(),
        }
    }

    fn focus(workspace: &str) -> WmCommand {
        WmCommand::FocusWorkspace {
            workspace: workspace.into(),
        }
    }

    #[test]
    fn reports_the_outputs_and_state_it_was_given() {
        let outputs = vec![output("eDP-1", true), output("DP-2", true)];
        let mut fake = FakeWm::with_state(outputs.clone(), sample_state());
        assert_eq!(fake.outputs().unwrap(), outputs);
        assert_eq!(fake.state().unwrap(), sample_state());

        let mut empty = FakeWm::new();
        assert_eq!(empty.outputs().unwrap(), []);
        assert_eq!(empty.state().unwrap(), WmState::default());
    }

    #[test]
    fn clones_share_one_fake() {
        let fake = FakeWm::new();
        let mut backend = fake.clone();
        fake.set_state(sample_state());
        fake.set_outputs(vec![output("DP-2", false)]);
        assert_eq!(backend.state().unwrap(), sample_state());
        assert_eq!(backend.outputs().unwrap(), [output("DP-2", false)]);

        backend.execute(&[focus("1")]).unwrap();
        assert_eq!(fake.executed(), [focus("1")]);
    }

    #[test]
    fn executes_in_order_with_one_outcome_per_command() {
        let mut fake = FakeWm::new();
        let commands = [
            WmCommand::MoveWorkspaceToOutput {
                workspace: "1".into(),
                output: ConnectorName::new("DP-2"),
            },
            move_window(),
            focus("1"),
            WmCommand::FocusOutput {
                output: ConnectorName::new("eDP-1"),
            },
        ];
        fake.fail_command(move_window(), "No matching container");

        let outcomes = fake.execute(&commands).unwrap();
        assert_eq!(
            outcomes,
            [
                CommandOutcome::Succeeded,
                CommandOutcome::Failed {
                    reason: "No matching container".into()
                },
                CommandOutcome::Succeeded,
                CommandOutcome::Succeeded,
            ]
        );
        assert_eq!(fake.executed(), commands);

        fake.clear_command_failures();
        assert_eq!(
            fake.execute(&[move_window()]).unwrap(),
            [CommandOutcome::Succeeded]
        );
        assert_eq!(fake.execute(&[]).unwrap(), []);
        assert_eq!(fake.executed().len(), 5);
    }

    #[test]
    fn executing_changes_no_state() {
        let mut fake = FakeWm::with_state(vec![output("eDP-1", true)], sample_state());
        fake.execute(&[move_window(), focus("1")]).unwrap();
        assert_eq!(fake.state().unwrap(), sample_state());
    }

    #[test]
    fn scripted_failures_are_returned_once_each_in_order() {
        let mut fake = FakeWm::with_state(vec![output("eDP-1", true)], sample_state());
        fake.fail_next(Call::State, WmError::NotRunning);
        fake.fail_next(Call::State, WmError::Connection("broken pipe".into()));
        fake.fail_next(Call::Outputs, WmError::Protocol("bad json".into()));
        fake.fail_next(Call::Execute, WmError::Connection("timed out".into()));
        fake.fail_next(Call::Subscribe, WmError::NotRunning);

        assert_eq!(fake.state(), Err(WmError::NotRunning));
        assert_eq!(fake.state(), Err(WmError::Connection("broken pipe".into())));
        assert_eq!(fake.state().unwrap(), sample_state());

        assert_eq!(fake.outputs(), Err(WmError::Protocol("bad json".into())));
        assert_eq!(fake.outputs().unwrap(), [output("eDP-1", true)]);

        assert_eq!(
            fake.execute(&[focus("1")]),
            Err(WmError::Connection("timed out".into()))
        );
        assert_eq!(fake.executed(), [], "a failed execute ran nothing");
        assert_eq!(
            fake.execute(&[focus("1")]).unwrap(),
            [CommandOutcome::Succeeded]
        );

        assert!(matches!(fake.subscribe(), Err(WmError::NotRunning)));
        assert_eq!(fake.subscriber_count(), 0);
        assert!(fake.subscribe().is_ok());
    }

    #[test]
    fn events_reach_every_subscription_in_order() {
        let fake = FakeWm::new();
        let first = fake.subscribe().unwrap();
        let second = fake.subscribe().unwrap();

        fake.emit(Ok(WmEvent::WorkspacesChanged));
        fake.emit(Err(WmError::Connection("reset by peer".into())));
        fake.emit(Ok(WmEvent::Resync));

        for subscription in [&first, &second] {
            assert_eq!(subscription.recv().unwrap(), Ok(WmEvent::WorkspacesChanged));
            assert_eq!(
                subscription.recv().unwrap(),
                Err(WmError::Connection("reset by peer".into()))
            );
            assert_eq!(subscription.recv().unwrap(), Ok(WmEvent::Resync));
            assert!(subscription.try_recv().is_err());
        }
    }

    #[test]
    fn dropping_a_subscription_ends_it_and_closed_ones_end() {
        let fake = FakeWm::new();
        let kept = fake.subscribe().unwrap();
        let dropped = fake.subscribe().unwrap();
        assert_eq!(fake.subscriber_count(), 2);

        drop(dropped);
        assert_eq!(fake.subscriber_count(), 1, "the guard unsubscribed at once");

        fake.emit(Ok(WmEvent::Restarting));
        fake.emit(Ok(WmEvent::Exiting));
        fake.close_subscriptions();
        assert_eq!(kept.recv().unwrap(), Ok(WmEvent::Restarting));
        assert_eq!(kept.recv().unwrap(), Ok(WmEvent::Exiting));
        assert!(kept.recv().is_err(), "channel closes after the last event");
        assert_eq!(fake.subscriber_count(), 0);
        drop(kept);
        assert_eq!(fake.subscriber_count(), 0);
    }

    #[test]
    fn a_subscription_may_outlive_the_fake() {
        let subscription = FakeWm::new().subscribe().unwrap();
        assert!(subscription.recv().is_err(), "no fake left to send");
        drop(subscription);
    }

    #[test]
    fn events_cross_threads() {
        let fake = FakeWm::new();
        let events = fake.subscribe().unwrap();
        let emitter = fake.clone();
        std::thread::spawn(move || emitter.emit(Ok(WmEvent::OutputsChanged)))
            .join()
            .unwrap();
        assert_eq!(events.recv().unwrap(), Ok(WmEvent::OutputsChanged));
    }

    #[test]
    fn usable_as_a_trait_object() {
        let fake = FakeWm::with_state(vec![output("eDP-1", true)], sample_state());
        let mut backend: Box<dyn WmIntegration + Send> = Box::new(fake.clone());
        assert_eq!(backend.state().unwrap(), sample_state());
        backend.execute(&[focus("2: web")]).unwrap();
        assert_eq!(fake.executed(), [focus("2: web")]);
    }

    #[test]
    fn snapshot_records_every_field_of_r_wm_1() {
        // R-WM-1: per workspace its name, monitor, visible and focused; per window its
        // container id, X11 window id, class, instance and workspace.
        let snapshot = WmSnapshot {
            workspaces: vec![WorkspaceSnapshot {
                name: "2: web".into(),
                monitor: MonitorId::Internal,
                visible: true,
                focused: true,
            }],
            windows: vec![window(7, 0x0140_0003, "2: web")],
            gone: Vec::new(),
        };
        let workspace = &snapshot.workspaces[0];
        assert_eq!(
            (
                workspace.name.as_str(),
                &workspace.monitor,
                workspace.visible,
                workspace.focused
            ),
            ("2: web", &MonitorId::Internal, true, true)
        );
        let window = &snapshot.windows[0];
        assert_eq!(window.id.container.get(), 7);
        assert_eq!(window.id.x11.get(), 0x0140_0003);
        assert_eq!(window.class.as_deref(), Some("Firefox"));
        assert_eq!(window.instance.as_deref(), Some("Navigator"));
        assert_eq!(window.workspace, "2: web");
    }
}
