//! An in-memory display system for tests, scripted from the test.
//!
//! [`FakeDisplay`] is the display system and the script handle; [`FakeDisplay::backend`]
//! opens a connection to it, a [`FakeBackend`], to hand to the code under test. Outputs
//! can be connected, disconnected and removed; an apply can be made to fail at any step,
//! to fail its rollback too, or to lose the connection; the connection can be dropped.
//!
//! An apply runs the steps [`FakeDisplay::steps`] lists, changing the state one step at a
//! time and reporting each change as a real display system would. A rollback restores the
//! state from before the apply and reports those changes too.
//!
//! The model is simple: every CRTC is free, the screen has no size limit unless
//! [`FakeDisplay::set_max_screen_size`] sets one, and a requested mode must match an offered
//! mode exactly (refresh rate in millihertz, if requested).

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
};

use super::{ApplyError, ApplyStep, BackendError, BackendEvent, DisplayBackend, EventReceiver};
use crate::model::{
    Capabilities, Connection, ConnectorName, Edid, Output, OutputConfig, OutputSettings,
    ResolvedLayout, Rotation,
};

/// The message of [`BackendError::ConnectionLost`] after [`FakeDisplay::drop_connection`].
pub const CONNECTION_DROPPED: &str = "fake connection dropped";

/// One step of an apply: what it does, and the output it belongs to, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub output: Option<ConnectorName>,
    pub kind: ApplyStep,
}

impl Step {
    /// A step that belongs to `output`.
    pub fn on(output: ConnectorName, kind: ApplyStep) -> Self {
        Self {
            output: Some(output),
            kind,
        }
    }

    /// A step that belongs to no output.
    pub fn global(kind: ApplyStep) -> Self {
        Self { output: None, kind }
    }
}

/// An in-memory display system and the handle that scripts it. Clones share the display.
/// See the [module docs](self).
#[derive(Debug, Clone)]
pub struct FakeDisplay {
    state: Arc<Mutex<State>>,
}

/// A connection to a [`FakeDisplay`]. Once its connection is dropped it stays unusable, as
/// [`DisplayBackend`] requires; open a new one with [`FakeDisplay::backend`].
#[derive(Debug)]
pub struct FakeBackend {
    state: Arc<Mutex<State>>,
    connection: u64,
}

#[derive(Debug)]
struct State {
    /// Configurations are kept with `primary` false; `primary` says which output is.
    outputs: BTreeMap<ConnectorName, Output>,
    primary: Option<ConnectorName>,
    subscribers: Vec<(u64, mpsc::Sender<Result<BackendEvent, BackendError>>)>,
    next_subscriber: u64,
    /// The connection backends opened now get; dropping the connection moves it on.
    connection: u64,
    fault: Option<(Step, Fault)>,
    /// How many applies failed at a scripted step so far.
    failed: usize,
    rollback_failure: Option<String>,
    /// Width and height the screen may not exceed; `None` for no limit.
    max_screen: Option<(u32, u32)>,
    applied: Vec<ResolvedLayout>,
    capabilities: BTreeMap<ConnectorName, Capabilities>,
}

#[derive(Debug)]
enum Fault {
    Fail(String),
    /// Fails this many applies, with an error that is worth another try.
    NotReady(usize),
    DropConnection,
}

impl FakeDisplay {
    /// A display that knows `outputs`, connected or not. If several are enabled as
    /// primary, the first is.
    pub fn new(outputs: impl IntoIterator<Item = Output>) -> Self {
        let mut primary = None;
        let outputs = outputs
            .into_iter()
            .map(|mut output| {
                if let OutputConfig::Enabled(settings) = &mut output.current {
                    if settings.primary && primary.is_none() {
                        primary = Some(output.connector.clone());
                    }
                    settings.primary = false;
                }
                (output.connector.clone(), output)
            })
            .collect();
        Self {
            state: Arc::new(Mutex::new(State {
                outputs,
                primary,
                subscribers: Vec::new(),
                next_subscriber: 0,
                connection: 0,
                fault: None,
                failed: 0,
                rollback_failure: None,
                max_screen: None,
                applied: Vec::new(),
                capabilities: BTreeMap::new(),
            })),
        }
    }

    /// Opens a new connection to this display.
    pub fn backend(&self) -> FakeBackend {
        FakeBackend {
            connection: self.lock().connection,
            state: Arc::clone(&self.state),
        }
    }

    /// Plugs a monitor in: adds `output`, or replaces the output on its connector, marks it
    /// connected and reports [`BackendEvent::Connected`]. The output does not become
    /// primary.
    pub fn connect(&self, mut output: Output) {
        output.connection = Connection::Connected;
        if let OutputConfig::Enabled(settings) = &mut output.current {
            settings.primary = false;
        }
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
    /// If the display has no output named `connector`.
    pub fn disconnect(&self, connector: &ConnectorName) {
        let mut state = self.lock();
        let output = state
            .outputs
            .get_mut(connector)
            .unwrap_or_else(|| panic!("fake display has no output {connector}"));
        output.connection = Connection::Disconnected;
        output.modes.clear();
        output.preferred_mode = None;
        output.edid = None;
        state.emit(BackendEvent::Disconnected(connector.clone()));
    }

    /// Switches every output off behind the daemon's back, as `xrandr --off` for each one
    /// does (a [`DisplayBackend::apply`] refuses to). Reports [`BackendEvent::Changed`] for
    /// each output that was enabled.
    pub fn switch_off_all(&self) {
        let mut state = self.lock();
        let enabled: Vec<ConnectorName> = state
            .outputs
            .values()
            .filter(|output| output.current.is_enabled())
            .map(|output| output.connector.clone())
            .collect();
        for connector in enabled {
            if let Some(output) = state.outputs.get_mut(&connector) {
                output.current = OutputConfig::Disabled;
            }
            state.emit(BackendEvent::Changed(connector));
        }
        state.primary = None;
    }

    /// Sets what `connector` shows, as `xrandr` run by the user does, past the checks of
    /// [`DisplayBackend::apply`] (an output that is disconnected can keep its mode that way).
    /// Reports [`BackendEvent::Changed`].
    ///
    /// # Panics
    ///
    /// If the display has no output named `connector`.
    pub fn set_by_hand(&self, connector: &ConnectorName, config: OutputConfig) {
        let mut state = self.lock();
        let output = state
            .outputs
            .get_mut(connector)
            .unwrap_or_else(|| panic!("fake display has no output {connector}"));
        output.current = config;
        state.emit(BackendEvent::Changed(connector.clone()));
    }

    /// Puts another monitor, with `edid`, on the connected output `connector`, keeping its
    /// modes and configuration, as a KVM switch or a dock port may. Reports only
    /// [`BackendEvent::Changed`], as X11 does for a new EDID on a connected output.
    ///
    /// # Panics
    ///
    /// If the display has no output named `connector`.
    pub fn swap_edid(&self, connector: &ConnectorName, edid: Edid) {
        let mut state = self.lock();
        let output = state
            .outputs
            .get_mut(connector)
            .unwrap_or_else(|| panic!("fake display has no output {connector}"));
        output.edid = Some(edid);
        state.emit(BackendEvent::Changed(connector.clone()));
    }

    /// Removes the output on `connector` altogether, as when a dock's connectors go away.
    /// Reports [`BackendEvent::Disconnected`].
    ///
    /// # Panics
    ///
    /// If the display has no output named `connector`.
    pub fn remove(&self, connector: &ConnectorName) {
        let mut state = self.lock();
        if state.outputs.remove(connector).is_none() {
            panic!("fake display has no output {connector}");
        }
        if state.primary.as_ref() == Some(connector) {
            state.primary = None;
        }
        state.emit(BackendEvent::Disconnected(connector.clone()));
    }

    /// The steps an apply of `layout` would run now, in order:
    ///
    /// 1. [`ApplyStep::Disable`] for every enabled output whose configuration changes,
    ///    including those that are enabled again afterwards;
    /// 2. one [`ApplyStep::ScreenSize`], if any output changes;
    /// 3. [`ApplyStep::Scale`], then [`ApplyStep::Configure`], for every output the layout
    ///    enables with a new configuration;
    /// 4. [`ApplyStep::Primary`], if the primary output changes: on the new primary output,
    ///    or on none to clear it.
    ///
    /// Empty for a layout that changes nothing or that apply would reject.
    pub fn steps(&self, layout: &ResolvedLayout) -> Vec<Step> {
        let state = self.lock();
        if state.validate(layout).is_err() {
            return Vec::new();
        }
        state.steps(layout)
    }

    /// Makes the next apply that reaches `step` fail there with `reason`, after running the
    /// steps before it. That apply then rolls back, unless
    /// [`fail_rollback`](Self::fail_rollback) is armed. Fires once; replaces an earlier
    /// [`fail_apply_at`](Self::fail_apply_at) or
    /// [`drop_connection_at`](Self::drop_connection_at).
    pub fn fail_apply_at(&self, step: Step, reason: impl Into<String>) {
        self.lock().fault = Some((step, Fault::Fail(reason.into())));
    }

    /// Makes the next `times` applies that reach `step` fail there as a dock that is not
    /// ready does: the layout before is restored and the error
    /// [is retryable](ApplyError::is_retryable). Replaces an earlier fault.
    pub fn not_ready_at(&self, step: Step, times: usize) {
        self.lock().fault = (times > 0).then_some((step, Fault::NotReady(times)));
    }

    /// How many applies failed at a scripted step so far.
    pub fn failed_applies(&self) -> usize {
        self.lock().failed
    }

    /// Makes the next apply that reaches `step` lose the connection there, as
    /// [`drop_connection`](Self::drop_connection) does, after running the steps before it.
    /// No rollback happens: the layout stays partly applied. Fires once; replaces an earlier
    /// [`fail_apply_at`](Self::fail_apply_at) or
    /// [`drop_connection_at`](Self::drop_connection_at).
    pub fn drop_connection_at(&self, step: Step) {
        self.lock().fault = Some((step, Fault::DropConnection));
    }

    /// Makes the next rollback fail with `reason`: the apply returns
    /// [`ApplyError::RollbackFailed`] and the layout stays partly applied. Fires once.
    pub fn fail_rollback(&self, reason: impl Into<String>) {
        self.lock().rollback_failure = Some(reason.into());
    }

    /// Makes applies reject, before anything changes, a layout whose enabled outputs do
    /// not fit in a screen of `width` × `height` pixels.
    pub fn set_max_screen_size(&self, width: u32, height: u32) {
        self.lock().max_screen = Some((width, height));
    }

    /// What [`DisplayBackend::capabilities`] reports for `output` from now on. An apply does
    /// not check it.
    pub fn set_capabilities(&self, output: ConnectorName, capabilities: Capabilities) {
        self.lock().capabilities.insert(output, capabilities);
    }

    /// Drops the connection: every subscription receives a
    /// [`BackendError::ConnectionLost`] item and then closes, and every backend opened so
    /// far fails with that error from now on. Backends opened afterwards work.
    pub fn drop_connection(&self) {
        self.lock().drop_connection();
    }

    /// The layouts applied successfully so far, oldest first.
    pub fn applied(&self) -> Vec<ResolvedLayout> {
        self.lock().applied.clone()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    // A test that panicked while holding the lock leaves consistent state behind.
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    fn emit(&mut self, event: BackendEvent) {
        self.subscribers
            .retain(|(_, subscriber)| subscriber.send(Ok(event.clone())).is_ok());
    }

    fn drop_connection(&mut self) {
        self.connection += 1;
        for (_, subscriber) in self.subscribers.drain(..) {
            // A receiver that is gone needs no notice.
            let _ = subscriber.send(Err(lost(CONNECTION_DROPPED)));
        }
    }

    /// The outputs as a query reports them, with the primary flag set.
    fn view(&self) -> BTreeMap<ConnectorName, Output> {
        let mut outputs = self.outputs.clone();
        if let Some(primary) = &self.primary
            && let Some(OutputConfig::Enabled(settings)) =
                outputs.get_mut(primary).map(|output| &mut output.current)
        {
            settings.primary = true;
        }
        outputs
    }

    /// The primary output as a query reports it.
    fn effective_primary(&self) -> Option<&ConnectorName> {
        self.primary
            .as_ref()
            .filter(|primary| self.outputs[*primary].current.is_enabled())
    }

    fn validate(&self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        layout.validate()?;
        for (connector, config) in &layout.outputs {
            let output = self
                .outputs
                .get(connector)
                .ok_or_else(|| rejected(Some(connector), "no such output".to_owned()))?;
            if let Some(settings) = config.settings()
                && !output.offers(&settings.mode)
            {
                let mode = settings.mode;
                let reason = format!("mode {}x{} not offered", mode.width, mode.height);
                return Err(rejected(Some(connector), reason));
            }
        }
        if let Some((max_width, max_height)) = self.max_screen {
            let (width, height) = screen_size(layout);
            if width > u64::from(max_width) || height > u64::from(max_height) {
                let reason =
                    format!("screen {width}x{height} exceeds the maximum {max_width}x{max_height}");
                return Err(rejected(None, reason));
            }
        }
        if layout.outputs.values().any(OutputConfig::is_enabled) {
            Ok(())
        } else {
            Err(ApplyError::NoEnabledOutput)
        }
    }

    /// What `layout` sets `connector` to, with `primary` false.
    fn target(layout: &ResolvedLayout, connector: &ConnectorName) -> OutputConfig {
        match layout.outputs.get(connector) {
            None | Some(OutputConfig::Disabled) => OutputConfig::Disabled,
            Some(OutputConfig::Enabled(settings)) => OutputConfig::Enabled(OutputSettings {
                primary: false,
                ..*settings
            }),
        }
    }

    fn steps(&self, layout: &ResolvedLayout) -> Vec<Step> {
        let changed: Vec<(&ConnectorName, &Output)> = self
            .outputs
            .iter()
            .filter(|(connector, output)| output.current != Self::target(layout, connector))
            .collect();
        let mut steps: Vec<Step> = changed
            .iter()
            .filter(|(_, output)| output.current.is_enabled())
            .map(|(connector, _)| Step::on((*connector).clone(), ApplyStep::Disable))
            .collect();
        if !changed.is_empty() {
            steps.push(Step::global(ApplyStep::ScreenSize));
        }
        for (connector, _) in &changed {
            if Self::target(layout, connector).is_enabled() {
                steps.push(Step::on((*connector).clone(), ApplyStep::Scale));
                steps.push(Step::on((*connector).clone(), ApplyStep::Configure));
            }
        }
        let new_primary = layout
            .outputs
            .iter()
            .find(|(_, config)| config.settings().is_some_and(|settings| settings.primary))
            .map(|(connector, _)| connector.clone());
        if new_primary.as_ref() != self.effective_primary() {
            steps.push(Step {
                output: new_primary,
                kind: ApplyStep::Primary,
            });
        }
        steps
    }

    /// Runs `step` and reports every output whose queried state it changed.
    fn run(&mut self, step: &Step, layout: &ResolvedLayout) {
        let before = self.view();
        match (step.kind, &step.output) {
            (ApplyStep::Disable, Some(connector)) => {
                self.output_mut(connector).current = OutputConfig::Disabled;
            }
            (ApplyStep::Configure, Some(connector)) => {
                self.output_mut(connector).current = Self::target(layout, connector);
            }
            (ApplyStep::Primary, output) => self.primary.clone_from(output),
            // The scale is set on a disabled output and the screen size is not modelled:
            // neither changes what a query reports.
            _ => {}
        }
        self.report_changes(&before);
    }

    fn output_mut(&mut self, connector: &ConnectorName) -> &mut Output {
        self.outputs
            .get_mut(connector)
            .expect("steps name only known outputs")
    }

    /// Reports every output whose queried state differs from `before`.
    fn report_changes(&mut self, before: &BTreeMap<ConnectorName, Output>) {
        let changed: Vec<ConnectorName> = self
            .view()
            .into_iter()
            .filter(|(connector, output)| before.get(connector) != Some(output))
            .map(|(connector, _)| connector)
            .collect();
        for connector in changed {
            self.emit(BackendEvent::Changed(connector));
        }
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.validate(layout)?;
        let saved = (self.outputs.clone(), self.primary.clone());
        for step in self.steps(layout) {
            if self.fault.as_ref().is_some_and(|(at, _)| *at == step) {
                let (_, fault) = self.fault.take().expect("checked above");
                return Err(self.fault_at(step, fault, saved));
            }
            self.run(&step, layout);
        }
        self.applied.push(layout.clone());
        Ok(())
    }

    /// Ends an apply at `step` with `fault`; `saved` is the state from before the apply.
    fn fault_at(
        &mut self,
        step: Step,
        fault: Fault,
        saved: (BTreeMap<ConnectorName, Output>, Option<ConnectorName>),
    ) -> ApplyError {
        self.failed += 1;
        let (reason, retryable) = match fault {
            Fault::DropConnection => {
                self.drop_connection();
                return lost(CONNECTION_DROPPED).into();
            }
            Fault::Fail(reason) => (reason, false),
            Fault::NotReady(times) => {
                if times > 1 {
                    self.fault = Some((step.clone(), Fault::NotReady(times - 1)));
                }
                ("not ready".to_owned(), true)
            }
        };
        if let Some(rollback_reason) = self.rollback_failure.take() {
            return ApplyError::RollbackFailed {
                output: step.output,
                step: step.kind,
                reason,
                rollback_reason,
            };
        }
        let before = self.view();
        (self.outputs, self.primary) = saved;
        self.report_changes(&before);
        ApplyError::StepFailed {
            output: step.output,
            step: step.kind,
            reason,
            retryable,
        }
    }
}

fn lost(message: &str) -> BackendError {
    BackendError::ConnectionLost(message.to_owned())
}

fn rejected(connector: Option<&ConnectorName>, reason: String) -> ApplyError {
    ApplyError::Rejected {
        output: connector.cloned(),
        reason,
    }
}

/// The screen size `layout` needs: the bottom-right corner of its farthest enabled output,
/// with each output's mode rotated and scaled.
fn screen_size(layout: &ResolvedLayout) -> (u64, u64) {
    let extent = |position: i32, length: u32, factor: f64| {
        let length = (f64::from(length) * factor).ceil() as i64;
        u64::try_from(i64::from(position) + length).unwrap_or(0)
    };
    layout
        .outputs
        .values()
        .filter_map(OutputConfig::settings)
        .map(|settings| {
            let (width, height) = match settings.rotation {
                Rotation::Normal | Rotation::Inverted => {
                    (settings.mode.width, settings.mode.height)
                }
                Rotation::Left | Rotation::Right => (settings.mode.height, settings.mode.width),
            };
            (
                extent(settings.position.x, width, settings.scale.x.to_f64()),
                extent(settings.position.y, height, settings.scale.y.to_f64()),
            )
        })
        .fold((0, 0), |(w, h), (x, y)| (w.max(x), h.max(y)))
}

impl FakeBackend {
    /// The shared state, or the lost connection if this backend's connection was dropped.
    fn connected(&self) -> Result<MutexGuard<'_, State>, BackendError> {
        let state = lock(&self.state);
        if state.connection == self.connection {
            Ok(state)
        } else {
            Err(lost(CONNECTION_DROPPED))
        }
    }
}

impl DisplayBackend for FakeBackend {
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        Ok(self.connected()?.view().into_values().collect())
    }

    fn capabilities(&self) -> Result<BTreeMap<ConnectorName, Capabilities>, BackendError> {
        Ok(self.connected()?.capabilities.clone())
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.connected()?.apply(layout)
    }

    fn subscribe(&self) -> Result<EventReceiver, BackendError> {
        let (sender, receiver) = mpsc::channel();
        let mut state = self.connected()?;
        let id = state.next_subscriber;
        state.next_subscriber += 1;
        state.subscribers.push((id, sender));
        drop(state);
        // Like a real subscription with its own connection, it keeps the display alive and
        // outlives the backend that created it.
        let guard = Unsubscribe {
            state: Arc::clone(&self.state),
            id,
        };
        Ok(EventReceiver::new(receiver, guard))
    }
}

/// The guard of a fake subscription: forgets the subscription when it is dropped, as a real
/// backend stops its thread.
struct Unsubscribe {
    state: Arc<Mutex<State>>,
    id: u64,
}

impl Drop for Unsubscribe {
    fn drop(&mut self) {
        lock(&self.state)
            .subscribers
            .retain(|(id, _)| *id != self.id);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::TryRecvError;

    use super::*;
    use crate::model::{Mode, Position, Reflection, RefreshRate, Rotation, Scale};

    fn connector(name: &str) -> ConnectorName {
        ConnectorName::new(name)
    }

    fn on(name: &str, kind: ApplyStep) -> Step {
        Step::on(connector(name), kind)
    }

    fn mode(width: u32, height: u32) -> Mode {
        Mode {
            width,
            height,
            refresh: RefreshRate::from_millihertz(60_000),
            interlaced: false,
        }
    }

    fn enabled(x: i32, primary: bool) -> OutputConfig {
        OutputConfig::Enabled(OutputSettings {
            mode: mode(1920, 1080).into(),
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

    fn layout<const N: usize>(outputs: [(&str, OutputConfig); N]) -> ResolvedLayout {
        ResolvedLayout {
            outputs: outputs
                .into_iter()
                .map(|(name, config)| (connector(name), config))
                .collect(),
        }
    }

    /// A monitor on the left as primary and a laptop panel to its right.
    fn docked() -> FakeDisplay {
        FakeDisplay::new([
            output("DP-1", enabled(0, true)),
            output("eDP-1", enabled(1920, false)),
        ])
    }

    /// The layout [`docked`] has.
    fn docked_layout() -> ResolvedLayout {
        layout([("DP-1", enabled(0, true)), ("eDP-1", enabled(1920, false))])
    }

    /// The panel moves to the left and becomes primary, the monitor goes off.
    fn undocked() -> ResolvedLayout {
        layout([("eDP-1", enabled(0, true))])
    }

    /// Both stay on; the panel moves to the left and the monitor to its right.
    fn swapped() -> ResolvedLayout {
        layout([("eDP-1", enabled(0, false)), ("DP-1", enabled(1920, true))])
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
        receiver.receiver().try_iter().collect()
    }

    fn changed(names: &[&str]) -> Vec<Result<BackendEvent, BackendError>> {
        names
            .iter()
            .map(|name| Ok(BackendEvent::Changed(connector(name))))
            .collect()
    }

    #[test]
    fn query_reports_every_output_in_connector_order_with_primary() {
        let outputs = docked().backend().query().unwrap();
        let names: Vec<_> = outputs.iter().map(|o| o.connector.as_str()).collect();
        assert_eq!(names, ["DP-1", "eDP-1"]);
        assert_eq!(outputs[0].current, enabled(0, true));
        assert_eq!(outputs[1].current, enabled(1920, false));
    }

    #[test]
    fn apply_sets_listed_outputs_and_turns_the_rest_off() {
        let display = docked();
        let mut backend = display.backend();
        backend.apply(&undocked()).unwrap();
        assert_eq!(current(&backend, "eDP-1"), enabled(0, true));
        assert_eq!(current(&backend, "DP-1"), OutputConfig::Disabled);
        assert_eq!(display.applied(), [undocked()]);
    }

    #[test]
    fn steps_follow_a_randr_request_sequence() {
        assert_eq!(
            docked().steps(&undocked()),
            [
                on("DP-1", ApplyStep::Disable),
                on("eDP-1", ApplyStep::Disable),
                Step::global(ApplyStep::ScreenSize),
                on("eDP-1", ApplyStep::Scale),
                on("eDP-1", ApplyStep::Configure),
                on("eDP-1", ApplyStep::Primary),
            ]
        );
    }

    #[test]
    fn steps_disable_outputs_that_stay_enabled_and_clear_primary() {
        let no_primary = layout([("DP-1", enabled(1920, false)), ("eDP-1", enabled(0, false))]);
        assert_eq!(
            docked().steps(&no_primary),
            [
                on("DP-1", ApplyStep::Disable),
                on("eDP-1", ApplyStep::Disable),
                Step::global(ApplyStep::ScreenSize),
                on("DP-1", ApplyStep::Scale),
                on("DP-1", ApplyStep::Configure),
                on("eDP-1", ApplyStep::Scale),
                on("eDP-1", ApplyStep::Configure),
                Step::global(ApplyStep::Primary),
            ]
        );
    }

    #[test]
    fn steps_leave_unchanged_outputs_alone() {
        let display = docked();
        assert!(display.steps(&docked_layout()).is_empty());
        let panel_off = layout([("DP-1", enabled(0, true))]);
        assert_eq!(
            display.steps(&panel_off),
            [
                on("eDP-1", ApplyStep::Disable),
                Step::global(ApplyStep::ScreenSize)
            ]
        );
    }

    #[test]
    fn apply_reports_every_change_a_step_makes() {
        let display = docked();
        let mut backend = display.backend();
        let events = backend.subscribe().unwrap();
        backend.apply(&undocked()).unwrap();
        // Disable DP-1, disable eDP-1, configure eDP-1, make eDP-1 primary.
        assert_eq!(
            drain(&events),
            changed(&["DP-1", "eDP-1", "eDP-1", "eDP-1"])
        );
    }

    #[test]
    fn apply_rejects_a_layout_without_enabled_outputs() {
        let display = docked();
        let mut backend = display.backend();
        let before = backend.query().unwrap();
        let all_off = layout([("eDP-1", OutputConfig::Disabled)]);
        assert_eq!(backend.apply(&all_off), Err(ApplyError::NoEnabledOutput));
        assert_eq!(
            backend.apply(&ResolvedLayout::default()),
            Err(ApplyError::NoEnabledOutput)
        );
        assert_eq!(backend.query().unwrap(), before);
        assert!(display.applied().is_empty());
        assert!(display.steps(&all_off).is_empty());
    }

    #[test]
    fn apply_rejects_an_invalid_layout() {
        let display = docked();
        let mut backend = display.backend();
        let before = backend.query().unwrap();
        let two_primaries = layout([("eDP-1", enabled(0, true)), ("DP-1", enabled(1920, true))]);
        assert_eq!(
            backend.apply(&two_primaries),
            Err(ApplyError::Rejected {
                output: Some(connector("eDP-1")),
                reason: "DP-1 is primary too".into(),
            })
        );
        let left_of_zero = layout([("eDP-1", enabled(-1920, true))]);
        assert_eq!(
            backend.apply(&left_of_zero),
            Err(ApplyError::Rejected {
                output: Some(connector("eDP-1")),
                reason: "position -1920,0 is negative".into(),
            })
        );
        assert_eq!(backend.query().unwrap(), before);
        assert!(display.applied().is_empty());
        assert!(display.steps(&two_primaries).is_empty());
    }

    #[test]
    fn apply_rejects_an_unknown_connector_before_changing_anything() {
        let display = docked();
        let mut backend = display.backend();
        let events = backend.subscribe().unwrap();
        let with_hdmi = layout([
            ("eDP-1", enabled(0, true)),
            ("HDMI-1", enabled(1920, false)),
        ]);
        assert_eq!(
            backend.apply(&with_hdmi),
            Err(ApplyError::Rejected {
                output: Some(connector("HDMI-1")),
                reason: "no such output".into(),
            })
        );
        assert!(drain(&events).is_empty());
    }

    #[test]
    fn apply_rejects_a_mode_the_output_does_not_offer() {
        let display = docked();
        let mut backend = display.backend();
        let before = backend.query().unwrap();
        let OutputConfig::Enabled(mut settings) = enabled(0, true) else {
            unreachable!()
        };
        settings.mode.width = 3840;
        settings.mode.height = 2160;
        let too_big = layout([("eDP-1", OutputConfig::Enabled(settings))]);
        assert_eq!(
            backend.apply(&too_big),
            Err(ApplyError::Rejected {
                output: Some(connector("eDP-1")),
                reason: "mode 3840x2160 not offered".into(),
            })
        );
        assert_eq!(backend.query().unwrap(), before);
    }

    #[test]
    fn a_mode_without_rate_is_offered_only_to_requests_without_rate() {
        let without_rate = Mode {
            refresh: None,
            ..mode(1280, 1024)
        };
        let mut panel = output("eDP-1", OutputConfig::Disabled);
        panel.modes = vec![without_rate];
        let display = FakeDisplay::new([panel]);
        let mut backend = display.backend();
        let OutputConfig::Enabled(mut settings) = enabled(0, true) else {
            unreachable!()
        };

        settings.mode = mode(1280, 1024).into();
        let with_rate = layout([("eDP-1", OutputConfig::Enabled(settings))]);
        assert_eq!(
            backend.apply(&with_rate),
            Err(ApplyError::Rejected {
                output: Some(connector("eDP-1")),
                reason: "mode 1280x1024 not offered".into(),
            })
        );

        settings.mode = without_rate.into();
        assert_eq!(settings.mode.refresh, None);
        let any_rate = layout([("eDP-1", OutputConfig::Enabled(settings))]);
        assert_eq!(backend.apply(&any_rate), Ok(()));
    }

    #[test]
    fn apply_rejects_a_screen_larger_than_the_maximum_for_no_output() {
        let display = docked();
        display.set_max_screen_size(3000, 2000);
        let mut backend = display.backend();
        let events = backend.subscribe().unwrap();
        let before = backend.query().unwrap();

        // Side by side, the two outputs need a screen 3840 pixels wide.
        assert_eq!(
            backend.apply(&swapped()),
            Err(ApplyError::Rejected {
                output: None,
                reason: "screen 3840x1080 exceeds the maximum 3000x2000".into(),
            })
        );
        assert!(display.steps(&swapped()).is_empty());

        // Rotated and scaled by 2, the panel alone needs 2160x3840.
        let OutputConfig::Enabled(mut settings) = enabled(0, true) else {
            unreachable!()
        };
        settings.rotation = Rotation::Left;
        settings.scale = Scale::uniform(2.0).unwrap();
        let rotated = layout([("eDP-1", OutputConfig::Enabled(settings))]);
        assert_eq!(
            backend.apply(&rotated),
            Err(ApplyError::Rejected {
                output: None,
                reason: "screen 2160x3840 exceeds the maximum 3000x2000".into(),
            })
        );

        assert_eq!(backend.query().unwrap(), before);
        assert!(drain(&events).is_empty());
        assert!(display.applied().is_empty());

        // A layout that fits goes through.
        backend.apply(&undocked()).unwrap();
        assert_eq!(display.applied(), [undocked()]);
    }

    #[test]
    fn a_failure_at_every_step_rolls_back_and_names_the_step() {
        for target in [undocked(), swapped()] {
            for (index, step) in docked().steps(&target).into_iter().enumerate() {
                let display = docked();
                let mut backend = display.backend();
                let events = backend.subscribe().unwrap();
                let before = backend.query().unwrap();
                display.fail_apply_at(step.clone(), "refused");

                assert_eq!(
                    backend.apply(&target),
                    Err(ApplyError::StepFailed {
                        output: step.output.clone(),
                        step: step.kind,
                        reason: "refused".into(),
                        retryable: false,
                    }),
                    "failure at {step:?}"
                );
                assert_eq!(backend.query().unwrap(), before, "state after {step:?}");
                assert!(display.applied().is_empty());
                // The steps before the failing one (the first is a disable) and the
                // rollback were reported as changes.
                let events = drain(&events);
                assert_eq!(events.is_empty(), index == 0, "events for {step:?}");
                assert!(
                    events
                        .iter()
                        .all(|event| matches!(event, Ok(BackendEvent::Changed(_))))
                );
            }
        }
    }

    #[test]
    fn rollback_is_reported_as_changes() {
        let display = docked();
        let mut backend = display.backend();
        let events = backend.subscribe().unwrap();
        display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "too large");
        assert!(backend.apply(&undocked()).is_err());
        // Two disables, then the rollback turns both back on.
        assert_eq!(drain(&events), changed(&["DP-1", "eDP-1", "DP-1", "eDP-1"]));
    }

    #[test]
    fn scripted_failure_fires_once() {
        let display = docked();
        let mut backend = display.backend();
        display.fail_apply_at(on("eDP-1", ApplyStep::Configure), "refused");
        assert!(backend.apply(&undocked()).is_err());
        backend.apply(&undocked()).unwrap();
        assert_eq!(current(&backend, "eDP-1"), enabled(0, true));
    }

    #[test]
    fn scripted_failure_waits_for_an_apply_that_reaches_its_step() {
        let display = docked();
        let mut backend = display.backend();
        display.fail_apply_at(on("DP-1", ApplyStep::Scale), "refused");
        // DP-1 goes off: no scale step for it, so this apply succeeds.
        backend.apply(&undocked()).unwrap();
        assert!(matches!(
            backend.apply(&docked_layout()),
            Err(ApplyError::StepFailed {
                step: ApplyStep::Scale,
                ..
            })
        ));
    }

    #[test]
    fn failed_rollback_leaves_the_layout_partly_applied() {
        let display = docked();
        let mut backend = display.backend();
        display.fail_apply_at(on("eDP-1", ApplyStep::Primary), "refused");
        display.fail_rollback("bad match");
        assert_eq!(
            backend.apply(&undocked()),
            Err(ApplyError::RollbackFailed {
                output: Some(connector("eDP-1")),
                step: ApplyStep::Primary,
                reason: "refused".into(),
                rollback_reason: "bad match".into(),
            })
        );
        // Every step before the primary one ran.
        assert_eq!(current(&backend, "DP-1"), OutputConfig::Disabled);
        assert_eq!(current(&backend, "eDP-1"), enabled(0, false));

        // The rollback failure fires once.
        display.fail_apply_at(on("DP-1", ApplyStep::Configure), "refused");
        let before = backend.query().unwrap();
        assert!(matches!(
            backend.apply(&docked_layout()),
            Err(ApplyError::StepFailed { .. })
        ));
        assert_eq!(backend.query().unwrap(), before);
    }

    #[test]
    fn connection_lost_during_apply_leaves_the_layout_partly_applied() {
        let display = docked();
        let mut backend = display.backend();
        let events = backend.subscribe().unwrap();
        display.drop_connection_at(on("eDP-1", ApplyStep::Scale));

        assert_eq!(
            backend.apply(&undocked()),
            Err(ApplyError::Backend(lost(CONNECTION_DROPPED)))
        );
        assert_eq!(
            drain(&events),
            [
                Ok(BackendEvent::Changed(connector("DP-1"))),
                Ok(BackendEvent::Changed(connector("eDP-1"))),
                Err(lost(CONNECTION_DROPPED)),
            ]
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Disconnected));

        let fresh = display.backend();
        assert_eq!(current(&fresh, "DP-1"), OutputConfig::Disabled);
        assert_eq!(current(&fresh, "eDP-1"), OutputConfig::Disabled);
    }

    #[test]
    fn outputs_appear_and_disappear() {
        let display = docked();
        let backend = display.backend();
        let events = backend.subscribe().unwrap();

        display.connect(Output {
            connection: Connection::Disconnected,
            ..output("HDMI-1", OutputConfig::Disabled)
        });
        display.disconnect(&connector("eDP-1"));
        display.remove(&connector("HDMI-1"));

        assert_eq!(
            drain(&events),
            [
                Ok(BackendEvent::Connected(connector("HDMI-1"))),
                Ok(BackendEvent::Disconnected(connector("eDP-1"))),
                Ok(BackendEvent::Disconnected(connector("HDMI-1"))),
            ]
        );
        let outputs = backend.query().unwrap();
        assert_eq!(outputs.len(), 2);
        let panel = outputs.iter().find(|o| o.connector == connector("eDP-1"));
        let panel = panel.unwrap();
        assert_eq!(panel.connection, Connection::Disconnected);
        assert!(panel.modes.is_empty() && panel.preferred_mode.is_none() && panel.edid.is_none());
        // X11 keeps the CRTC of an unplugged output until a layout turns it off.
        assert_eq!(panel.current, enabled(1920, false));
    }

    #[test]
    fn connect_marks_the_output_connected() {
        let display = docked();
        display.connect(Output {
            connection: Connection::Disconnected,
            ..output("HDMI-1", OutputConfig::Disabled)
        });
        let outputs = display.backend().query().unwrap();
        let hdmi = outputs.iter().find(|o| o.connector == connector("HDMI-1"));
        assert_eq!(hdmi.unwrap().connection, Connection::Connected);
    }

    #[test]
    fn removing_the_primary_output_clears_primary() {
        let display = docked();
        display.remove(&connector("DP-1"));
        let mut backend = display.backend();
        assert_eq!(current(&backend, "eDP-1"), enabled(1920, false));
        let panel_primary = layout([("eDP-1", enabled(1920, true))]);
        assert_eq!(
            display.steps(&panel_primary),
            [on("eDP-1", ApplyStep::Primary)]
        );
        backend.apply(&panel_primary).unwrap();
        assert_eq!(current(&backend, "eDP-1"), enabled(1920, true));
    }

    #[test]
    fn dropped_connection_ends_every_backend_for_good() {
        let display = docked();
        let mut backend = display.backend();
        let events = backend.subscribe().unwrap();
        display.drop_connection();

        assert_eq!(events.try_recv(), Ok(Err(lost(CONNECTION_DROPPED))));
        assert_eq!(events.try_recv(), Err(TryRecvError::Disconnected));
        assert_eq!(backend.query(), Err(lost(CONNECTION_DROPPED)));
        assert_eq!(
            backend.apply(&undocked()),
            Err(ApplyError::Backend(lost(CONNECTION_DROPPED)))
        );
        assert!(matches!(
            backend.subscribe(),
            Err(BackendError::ConnectionLost(_))
        ));

        let mut fresh = display.backend();
        let events = fresh.subscribe().unwrap();
        fresh.apply(&undocked()).unwrap();
        assert!(!drain(&events).is_empty());
        assert_eq!(backend.query(), Err(lost(CONNECTION_DROPPED)));
    }

    #[test]
    fn a_subscription_outlives_its_backend() {
        let display = docked();
        let backend = display.backend();
        let events = backend.subscribe().unwrap();
        drop(backend);
        display.disconnect(&connector("DP-1"));
        assert_eq!(
            events.try_recv(),
            Ok(Ok(BackendEvent::Disconnected(connector("DP-1"))))
        );
        // The subscription keeps the display alive: dropping every handle ends nothing.
        drop(display);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn display_and_backend_share_state() {
        let display = docked();
        let mut under_test: Box<dyn DisplayBackend> = Box::new(display.backend());
        display.fail_apply_at(on("eDP-1", ApplyStep::Configure), "no CRTC");
        assert!(under_test.apply(&undocked()).is_err());
        display.remove(&connector("eDP-1"));
        assert_eq!(under_test.query().unwrap().len(), 1);
    }

    #[test]
    fn a_swapped_edid_is_reported_as_a_change_only() {
        let display = docked();
        let events = display.backend().subscribe().unwrap();
        let edid = Edid::new(vec![9; 128]);
        display.swap_edid(&connector("DP-1"), edid.clone());
        assert_eq!(
            events.try_recv(),
            Ok(Ok(BackendEvent::Changed(connector("DP-1"))))
        );
        let outputs = display.backend().query().unwrap();
        let dp = outputs
            .iter()
            .find(|o| o.connector == connector("DP-1"))
            .unwrap();
        assert_eq!(dp.edid, Some(edid));
        assert_eq!(dp.connection, Connection::Connected);
        assert_eq!(dp.current, enabled(0, true));
    }

    #[test]
    fn subscription_closed_by_its_receiver_is_dropped() {
        let display = docked();
        drop(display.backend().subscribe().unwrap());
        assert!(display.lock().subscribers.is_empty());
    }

    #[test]
    fn dropping_the_guard_alone_closes_the_channel() {
        let display = docked();
        let (receiver, guard) = display.backend().subscribe().unwrap().into_parts();
        drop(guard);
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Disconnected));
    }
}
