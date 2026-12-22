//! A trial of a layout made for the monitors a client saw (R-GUI-8,
//! [`ApplyRequest::expect`]): applied only to those monitors, as the engine finds them
//! right before the apply.

use std::time::Duration;

use super::*;
use crate::hooks::{CommandSpec, Finish, ProcessResult};

/// What a client saw of [`laptop_only`]: the panel and `DP-1`.
fn seen() -> BTreeMap<MonitorId, ConnectorName> {
    [
        (MonitorId::Internal, connector("eDP-1")),
        (monitor(1), connector("DP-1")),
    ]
    .into()
}

fn trial_expecting(
    f: &mut Fixture,
    expect: BTreeMap<MonitorId, ConnectorName>,
) -> Result<TrialStarted, EngineError> {
    let request = ApplyRequest {
        expect: Some(expect),
        ..request(LayoutSource::Layout(extended()))
    };
    f.engine.trial_apply(&mut f.backend, &request)
}

/// A second monitor, plugged into `DP-2`.
fn plugged() -> Output {
    output("DP-2", Some(edid(2)), OutputConfig::Disabled)
}

#[test]
fn a_trial_for_the_monitors_connected_is_applied() {
    let mut f = Fixture::new(laptop_only());
    trial_expecting(&mut f, seen()).unwrap();
    assert!(f.shows(&extended_resolved()));
}

#[test]
fn a_monitor_plugged_in_after_the_client_looked_stops_the_trial() {
    let mut f = Fixture::new(laptop_only());
    f.display.connect(plugged());
    let error = trial_expecting(&mut f, seen()).unwrap_err();
    assert!(matches!(error, EngineError::SetupChanged), "{error:?}");
    assert!(f.display.applied().is_empty());
    assert!(!f.journal_exists());
    assert!(f.engine.trial_deadline().is_none());
}

#[test]
fn a_monitor_on_another_connector_stops_the_trial() {
    let mut f = Fixture::new(laptop_only());
    let mut moved = seen();
    moved.insert(monitor(1), connector("DP-3"));
    let error = trial_expecting(&mut f, moved).unwrap_err();
    assert!(matches!(error, EngineError::SetupChanged), "{error:?}");
    assert!(f.display.applied().is_empty());
}

/// A `pre_apply` hook that plugs in [`plugged`].
struct Plugs(FakeDisplay);

impl ProcessRunner for Plugs {
    fn run(&self, _: &CommandSpec, _: Duration) -> std::io::Result<ProcessResult> {
        self.0.connect(plugged());
        Ok(ProcessResult {
            finish: Finish::Exited(Some(0)),
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
        })
    }
}

#[test]
fn a_monitor_plugged_in_by_a_pre_apply_hook_stops_the_trial() {
    let mut f = Fixture::new(laptop_only());
    f.engine = Engine::new(
        f.dir.path().join("config"),
        f.dir.path().join("state"),
        Settings::default(),
        Box::new(f.clock.clone()),
    )
    .with_hooks(HookExec::new(
        Hooks {
            pre_apply: vec!["pre".into()],
            post_apply: Vec::new(),
        },
        Duration::from_secs(10),
        Box::new(Plugs(f.display.clone())),
    ));
    let error = trial_expecting(&mut f, seen()).unwrap_err();
    assert!(matches!(error, EngineError::SetupChanged), "{error:?}");
    assert!(f.display.applied().is_empty());
    assert!(!f.journal_exists());
}
