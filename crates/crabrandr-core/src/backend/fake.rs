//! An in-memory [`DisplayBackend`] for tests, scripted from the test.
//!
//! Clones share state: hand one clone to the code under test and script the other.
//! Outputs can be connected, disconnected and removed, the next apply can be made to fail at
//! a chosen output and step, and the connection can be dropped.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
};

use super::{ApplyError, ApplyStep, BackendError, BackendEvent, DisplayBackend, EventReceiver};
use crate::model::{Connection, ConnectorName, Output, OutputConfig, ResolvedLayout};

/// The message every error carries while the fake's connection is down.
const CONNECTION_LOST: &str = "fake connection dropped";

/// An in-memory display backend. See the [module docs](self).
#[derive(Debug, Clone, Default)]
pub struct FakeBackend {
    state: Arc<Mutex<State>>,
}

#[derive(Debug, Default)]
struct State {
    outputs: BTreeMap<ConnectorName, Output>,
    subscribers: Vec<mpsc::Sender<Result<BackendEvent, BackendError>>>,
    failure: Option<ScriptedFailure>,
    applied: Vec<ResolvedLayout>,
    disconnected: bool,
}

#[derive(Debug)]
struct ScriptedFailure {
    output: ConnectorName,
    step: ApplyStep,
    reason: String,
}

impl FakeBackend {
    /// A backend that knows `outputs`, connected or not.
    pub fn new(outputs: impl IntoIterator<Item = Output>) -> Self {
        let outputs = outputs
            .into_iter()
            .map(|output| (output.connector.clone(), output))
            .collect();
        Self {
            state: Arc::new(Mutex::new(State {
                outputs,
                ..State::default()
            })),
        }
    }

    /// Plugs a monitor in: adds `output`, or replaces the output on its connector, marks it
    /// connected and reports [`BackendEvent::Connected`].
    pub fn connect(&self, mut output: Output) {
        output.connection = Connection::Connected;
        let connector = output.connector.clone();
        let mut state = self.lock();
        state.outputs.insert(connector.clone(), output);
        state.emit(BackendEvent::Connected(connector));
    }

    /// Unplugs the monitor on `connector`: the output stays, without modes or EDID, and keeps
    /// its current configuration as X11 does. Reports [`BackendEvent::Disconnected`].
    ///
    /// # Panics
    ///
    /// If the backend has no output named `connector`.
    pub fn disconnect(&self, connector: &ConnectorName) {
        let mut state = self.lock();
        let output = state
            .outputs
            .get_mut(connector)
            .unwrap_or_else(|| panic!("fake backend has no output {connector}"));
        output.connection = Connection::Disconnected;
        output.modes.clear();
        output.preferred_mode = None;
        output.edid = None;
        state.emit(BackendEvent::Disconnected(connector.clone()));
    }

    /// Removes the output on `connector` altogether, as when a dock's connectors go away.
    /// Reports [`BackendEvent::Disconnected`].
    ///
    /// # Panics
    ///
    /// If the backend has no output named `connector`.
    pub fn remove(&self, connector: &ConnectorName) {
        let mut state = self.lock();
        if state.outputs.remove(connector).is_none() {
            panic!("fake backend has no output {connector}");
        }
        state.emit(BackendEvent::Disconnected(connector.clone()));
    }

    /// Makes the next apply that reaches `step` on `output` fail there with `reason`. That
    /// apply then changes nothing, as a backend that rolled back. The failure fires once.
    ///
    /// Each apply runs these steps: [`ApplyStep::Disable`] for every enabled output it turns
    /// off, then for every output it enables [`ApplyStep::Configure`], [`ApplyStep::Scale`]
    /// and, for the primary output, [`ApplyStep::Primary`].
    pub fn fail_apply_at(&self, output: ConnectorName, step: ApplyStep, reason: impl Into<String>) {
        self.lock().failure = Some(ScriptedFailure {
            output,
            step,
            reason: reason.into(),
        });
    }

    /// Drops the connection: every subscription receives a
    /// [`BackendError::ConnectionLost`] item and then closes; queries, applies and new
    /// subscriptions fail with that error until [`reconnect`](Self::reconnect).
    pub fn drop_connection(&self) {
        let mut state = self.lock();
        state.disconnected = true;
        for subscriber in state.subscribers.drain(..) {
            // A receiver that is gone needs no notice.
            let _ = subscriber.send(Err(connection_lost()));
        }
    }

    /// Makes the backend reachable again after [`drop_connection`](Self::drop_connection).
    pub fn reconnect(&self) {
        self.lock().disconnected = false;
    }

    /// The layouts applied successfully so far, oldest first.
    pub fn applied(&self) -> Vec<ResolvedLayout> {
        self.lock().applied.clone()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A test that panicked while holding the lock leaves consistent state behind.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn emit(&mut self, event: BackendEvent) {
        self.subscribers
            .retain(|subscriber| subscriber.send(Ok(event.clone())).is_ok());
    }

    fn check_connection(&self) -> Result<(), BackendError> {
        if self.disconnected {
            Err(connection_lost())
        } else {
            Ok(())
        }
    }

    /// The steps applying `layout` takes, in order.
    fn steps(&self, layout: &ResolvedLayout) -> Vec<(ConnectorName, ApplyStep)> {
        let turned_off = self.outputs.iter().filter(|(connector, output)| {
            output.current.is_enabled()
                && !layout
                    .outputs
                    .get(*connector)
                    .is_some_and(OutputConfig::is_enabled)
        });
        let disables = turned_off.map(|(connector, _)| (connector.clone(), ApplyStep::Disable));
        let enables = layout.outputs.iter().flat_map(|(connector, config)| {
            let steps: &[ApplyStep] = match config.settings() {
                None => &[],
                Some(settings) if settings.primary => {
                    &[ApplyStep::Configure, ApplyStep::Scale, ApplyStep::Primary]
                }
                Some(_) => &[ApplyStep::Configure, ApplyStep::Scale],
            };
            steps.iter().map(|step| (connector.clone(), *step))
        });
        disables.chain(enables).collect()
    }
}

fn connection_lost() -> BackendError {
    BackendError::ConnectionLost(CONNECTION_LOST.to_owned())
}

impl DisplayBackend for FakeBackend {
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        let state = self.lock();
        state.check_connection()?;
        Ok(state.outputs.values().cloned().collect())
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        let mut state = self.lock();
        state.check_connection()?;
        if let Some(unknown) = layout
            .outputs
            .keys()
            .find(|connector| !state.outputs.contains_key(*connector))
        {
            return Err(ApplyError::UnknownOutput(unknown.clone()));
        }
        if !layout.outputs.values().any(OutputConfig::is_enabled) {
            return Err(ApplyError::NoEnabledOutput);
        }

        if let Some(failure) = &state.failure
            && state
                .steps(layout)
                .contains(&(failure.output.clone(), failure.step))
        {
            let failure = state.failure.take().expect("checked above");
            return Err(ApplyError::StepFailed {
                output: failure.output,
                step: failure.step,
                reason: failure.reason,
            });
        }

        let mut changed = Vec::new();
        for (connector, output) in &mut state.outputs {
            let config = layout
                .outputs
                .get(connector)
                .copied()
                .unwrap_or(OutputConfig::Disabled);
            if output.current != config {
                output.current = config;
                changed.push(connector.clone());
            }
        }
        for connector in changed {
            state.emit(BackendEvent::Changed(connector));
        }
        state.applied.push(layout.clone());
        Ok(())
    }

    fn subscribe(&self) -> Result<EventReceiver, BackendError> {
        let mut state = self.lock();
        state.check_connection()?;
        let (sender, receiver) = mpsc::channel();
        state.subscribers.push(sender);
        Ok(receiver)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::TryRecvError;

    use super::*;
    use crate::model::{
        Edid, Mode, OutputSettings, Position, Reflection, RefreshRate, Rotation, Scale,
    };

    fn connector(name: &str) -> ConnectorName {
        ConnectorName::new(name)
    }

    fn mode(width: u32, height: u32) -> Mode {
        Mode {
            width,
            height,
            refresh: RefreshRate::from_millihertz(60_000).unwrap(),
            interlaced: false,
        }
    }

    fn enabled(width: u32, height: u32, x: i32, primary: bool) -> OutputConfig {
        OutputConfig::Enabled(OutputSettings {
            mode: mode(width, height).into(),
            position: Position { x, y: 0 },
            rotation: Rotation::Normal,
            reflection: Reflection::Normal,
            scale: Scale::ONE,
            primary,
        })
    }

    fn output(name: &str, current: OutputConfig) -> Output {
        Output {
            connector: connector(name),
            connection: Connection::Connected,
            modes: vec![mode(1920, 1080)],
            preferred_mode: Some(mode(1920, 1080)),
            current,
            edid: Some(Edid::new([0x00, 0xff, 0xff, 0xff])),
        }
    }

    /// A laptop panel that is on and a docked monitor that is off.
    fn laptop_and_monitor() -> FakeBackend {
        FakeBackend::new([
            output("eDP-1", enabled(1920, 1080, 0, true)),
            output("DP-1", OutputConfig::Disabled),
        ])
    }

    /// Panel on the left as primary, monitor to its right.
    fn extended() -> ResolvedLayout {
        ResolvedLayout {
            outputs: BTreeMap::from([
                (connector("eDP-1"), enabled(1920, 1080, 0, true)),
                (connector("DP-1"), enabled(1920, 1080, 1920, false)),
            ]),
        }
    }

    fn current(backend: &FakeBackend, name: &str) -> OutputConfig {
        backend
            .query()
            .unwrap()
            .into_iter()
            .find(|output| output.connector == connector(name))
            .unwrap()
            .current
    }

    fn drain(receiver: &EventReceiver) -> Vec<Result<BackendEvent, BackendError>> {
        receiver.try_iter().collect()
    }

    #[test]
    fn query_reports_every_output_in_connector_order() {
        let outputs = laptop_and_monitor().query().unwrap();
        let names: Vec<_> = outputs.iter().map(|o| o.connector.as_str()).collect();
        assert_eq!(names, ["DP-1", "eDP-1"]);
    }

    #[test]
    fn apply_sets_listed_outputs_and_turns_the_rest_off() {
        let mut backend = laptop_and_monitor();
        let only_monitor = ResolvedLayout {
            outputs: BTreeMap::from([(connector("DP-1"), enabled(1920, 1080, 0, true))]),
        };
        backend.apply(&only_monitor).unwrap();
        assert_eq!(current(&backend, "DP-1"), enabled(1920, 1080, 0, true));
        assert_eq!(current(&backend, "eDP-1"), OutputConfig::Disabled);
        assert_eq!(backend.applied(), [only_monitor]);
    }

    #[test]
    fn apply_reports_changed_outputs_to_subscribers() {
        let mut backend = laptop_and_monitor();
        let events = backend.subscribe().unwrap();
        backend.apply(&extended()).unwrap();
        assert_eq!(
            drain(&events),
            [Ok(BackendEvent::Changed(connector("DP-1")))]
        );
    }

    #[test]
    fn apply_rejects_a_layout_without_enabled_outputs() {
        let mut backend = laptop_and_monitor();
        let all_off = ResolvedLayout {
            outputs: BTreeMap::from([(connector("eDP-1"), OutputConfig::Disabled)]),
        };
        assert_eq!(backend.apply(&all_off), Err(ApplyError::NoEnabledOutput));
        assert_eq!(
            backend.apply(&ResolvedLayout::default()),
            Err(ApplyError::NoEnabledOutput)
        );
        assert_eq!(current(&backend, "eDP-1"), enabled(1920, 1080, 0, true));
        assert!(backend.applied().is_empty());
    }

    #[test]
    fn apply_rejects_an_unknown_connector() {
        let mut backend = laptop_and_monitor();
        let layout = ResolvedLayout {
            outputs: BTreeMap::from([(connector("HDMI-1"), enabled(1920, 1080, 0, true))]),
        };
        assert_eq!(
            backend.apply(&layout),
            Err(ApplyError::UnknownOutput(connector("HDMI-1")))
        );
    }

    #[test]
    fn scripted_failure_names_output_and_step_and_changes_nothing() {
        let mut backend = laptop_and_monitor();
        let events = backend.subscribe().unwrap();
        let before = backend.query().unwrap();
        backend.fail_apply_at(connector("DP-1"), ApplyStep::Scale, "transform rejected");

        assert_eq!(
            backend.apply(&extended()),
            Err(ApplyError::StepFailed {
                output: connector("DP-1"),
                step: ApplyStep::Scale,
                reason: "transform rejected".into(),
            })
        );
        assert_eq!(backend.query().unwrap(), before);
        assert!(drain(&events).is_empty());
        assert!(backend.applied().is_empty());

        // The failure fires once.
        backend.apply(&extended()).unwrap();
        assert_eq!(current(&backend, "DP-1"), enabled(1920, 1080, 1920, false));
    }

    #[test]
    fn scripted_failure_waits_for_an_apply_that_reaches_its_step() {
        let mut backend = laptop_and_monitor();
        backend.fail_apply_at(connector("eDP-1"), ApplyStep::Disable, "busy");
        // Keeps the panel on: no disable step, so this apply succeeds.
        backend.apply(&extended()).unwrap();

        let only_monitor = ResolvedLayout {
            outputs: BTreeMap::from([(connector("DP-1"), enabled(1920, 1080, 0, true))]),
        };
        assert_eq!(
            backend.apply(&only_monitor),
            Err(ApplyError::StepFailed {
                output: connector("eDP-1"),
                step: ApplyStep::Disable,
                reason: "busy".into(),
            })
        );
    }

    #[test]
    fn primary_step_runs_only_for_the_primary_output() {
        let mut backend = laptop_and_monitor();
        backend.fail_apply_at(connector("DP-1"), ApplyStep::Primary, "never reached");
        backend.apply(&extended()).unwrap();

        backend.fail_apply_at(connector("eDP-1"), ApplyStep::Primary, "refused");
        assert!(matches!(
            backend.apply(&extended()),
            Err(ApplyError::StepFailed {
                step: ApplyStep::Primary,
                ..
            })
        ));
    }

    #[test]
    fn outputs_appear_and_disappear() {
        let backend = laptop_and_monitor();
        let events = backend.subscribe().unwrap();

        backend.connect(Output {
            connection: Connection::Disconnected,
            ..output("HDMI-1", OutputConfig::Disabled)
        });
        backend.disconnect(&connector("DP-1"));
        backend.remove(&connector("HDMI-1"));

        assert_eq!(
            drain(&events),
            [
                Ok(BackendEvent::Connected(connector("HDMI-1"))),
                Ok(BackendEvent::Disconnected(connector("DP-1"))),
                Ok(BackendEvent::Disconnected(connector("HDMI-1"))),
            ]
        );
        let outputs = backend.query().unwrap();
        assert_eq!(outputs.len(), 2);
        let dp = outputs.iter().find(|o| o.connector == connector("DP-1"));
        let dp = dp.unwrap();
        assert_eq!(dp.connection, Connection::Disconnected);
        assert!(dp.modes.is_empty() && dp.preferred_mode.is_none() && dp.edid.is_none());
    }

    #[test]
    fn connect_marks_the_output_connected() {
        let backend = laptop_and_monitor();
        backend.connect(Output {
            connection: Connection::Disconnected,
            ..output("HDMI-1", OutputConfig::Disabled)
        });
        let outputs = backend.query().unwrap();
        let hdmi = outputs.iter().find(|o| o.connector == connector("HDMI-1"));
        assert_eq!(hdmi.unwrap().connection, Connection::Connected);
    }

    #[test]
    fn disconnected_output_keeps_its_configuration() {
        let backend = laptop_and_monitor();
        backend.disconnect(&connector("eDP-1"));
        assert_eq!(current(&backend, "eDP-1"), enabled(1920, 1080, 0, true));
    }

    #[test]
    fn dropped_connection_arrives_as_an_error_item_then_the_channel_closes() {
        let mut backend = laptop_and_monitor();
        let events = backend.subscribe().unwrap();
        backend.drop_connection();

        assert_eq!(
            events.try_recv(),
            Ok(Err(BackendError::ConnectionLost(CONNECTION_LOST.into())))
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Disconnected));

        assert!(matches!(
            backend.query(),
            Err(BackendError::ConnectionLost(_))
        ));
        assert!(matches!(
            backend.apply(&extended()),
            Err(ApplyError::Backend(BackendError::ConnectionLost(_)))
        ));
        assert!(matches!(
            backend.subscribe(),
            Err(BackendError::ConnectionLost(_))
        ));

        backend.reconnect();
        let events = backend.subscribe().unwrap();
        backend.apply(&extended()).unwrap();
        assert_eq!(
            drain(&events),
            [Ok(BackendEvent::Changed(connector("DP-1")))]
        );
    }

    #[test]
    fn clones_share_state() {
        let script = laptop_and_monitor();
        let mut under_test: Box<dyn DisplayBackend> = Box::new(script.clone());
        script.fail_apply_at(connector("DP-1"), ApplyStep::Configure, "no CRTC");
        assert!(under_test.apply(&extended()).is_err());
        script.remove(&connector("DP-1"));
        assert_eq!(under_test.query().unwrap().len(), 1);
    }

    #[test]
    fn subscription_closed_by_its_receiver_is_dropped() {
        let backend = laptop_and_monitor();
        drop(backend.subscribe().unwrap());
        backend.disconnect(&connector("DP-1"));
        assert!(backend.lock().subscribers.is_empty());
    }
}
