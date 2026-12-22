//! A profile whose internal panel mode the panel does not offer (R-PROF-1, SPEC §7 case 5).

use std::time::Duration;

use super::*;
use crate::hooks::{CommandSpec, Finish, ProcessResult};

/// [`extended`] as made on a laptop with a 2560x1440 panel, the monitor at `beside`.
fn from_another_laptop(beside: i32) -> Layout {
    let mut layout = extended();
    if let Some(OutputConfig::Enabled(panel)) = layout.outputs.get_mut(&MonitorId::Internal) {
        panel.mode = mode(2560, 1440).into();
    }
    layout.outputs.insert(monitor(1), settings(beside, true));
    layout
}

/// [`laptop_only`] with the profile `desk` holding `layout` for its setup.
fn fixture(layout: Layout) -> Fixture {
    let f = Fixture::new(laptop_only());
    f.create_profile("desk", f.fingerprint(), layout);
    f
}

fn desk() -> LayoutSource {
    LayoutSource::Profile("desk".to_owned())
}

fn matching(f: &mut Fixture) -> MatchAttempt {
    f.engine
        .apply_matching_gated(&mut f.backend, OPEN, &[], None, || false, || Some(()))
}

fn warned(problems: &[RecordProblem]) -> bool {
    matches!(problems, [RecordProblem::PanelMode(message)]
        if message == "eDP-1: mode 2560x1440 at 60 Hz is not offered, so the panel's \
            preferred mode 1920x1080 at 60 Hz was used; the profile is unchanged")
}

#[test]
fn an_apply_uses_the_preferred_mode_moves_the_neighbour_and_keeps_the_profile() {
    let mut f = fixture(from_another_laptop(2560));
    let before = f.profiles();
    let applied = f.apply(desk()).unwrap();
    assert_eq!(applied.layout, extended_resolved());
    assert!(f.shows(&extended_resolved()));
    assert!(warned(&applied.problems), "{:?}", applied.problems);
    assert_eq!(applied.saved, SaveResult::Unchanged("desk".to_owned()));
    assert_eq!(f.profiles(), before);
}

#[test]
fn saving_for_another_setup_keeps_the_stored_mode() {
    let mut f = Fixture::new(laptop_only());
    let other = Fingerprint::new("0".repeat(64));
    f.create_profile("desk", other, from_another_laptop(2560));
    let applied = f.apply(desk()).unwrap();
    let SaveResult::Created(name) = applied.saved else {
        panic!("{:?}", applied.saved);
    };
    let saved = f.profiles().into_iter().find(|p| p.name == name).unwrap();
    assert_eq!(saved.layout, from_another_laptop(2560));
}

#[test]
fn the_daemon_applies_once_and_then_finds_it_shown() {
    let mut f = fixture(from_another_laptop(2560));
    let before = f.profiles();
    let attempt = matching(&mut f);
    assert!(attempt.unavailable.is_none(), "{attempt:?}");
    let Ok(Matched::Applied { applied, .. }) = attempt.result else {
        panic!("{attempt:?}");
    };
    assert!(warned(&applied.problems), "{:?}", applied.problems);
    let count = f.display.applied().len();
    let again = matching(&mut f);
    assert!(
        matches!(again.result, Ok(Matched::AlreadyShown { .. })),
        "{again:?}"
    );
    assert_eq!(f.display.applied().len(), count);
    assert_eq!(f.profiles(), before);
}

/// A `pre_apply` hook that, with `adds_mode`, gives the panel the 2560x1440 mode.
struct Hook {
    display: FakeDisplay,
    adds_mode: bool,
    runs: Arc<Mutex<u32>>,
}

impl ProcessRunner for Hook {
    fn run(&self, _spec: &CommandSpec, _timeout: Duration) -> std::io::Result<ProcessResult> {
        *self.runs.lock().unwrap() += 1;
        if self.adds_mode {
            let current = self.display.backend().query().unwrap();
            let mut panel = current
                .into_iter()
                .find(|o| o.connector == connector("eDP-1"))
                .unwrap();
            panel.modes.push(mode(2560, 1440));
            self.display.connect(panel);
        }
        Ok(ProcessResult {
            finish: Finish::Exited(Some(0)),
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
        })
    }
}

/// `desk` on screen with the preferred mode, and an engine with a `pre_apply` [`Hook`].
fn shown_with_hook(adds_mode: bool) -> (Fixture, Arc<Mutex<u32>>) {
    let mut f = fixture(from_another_laptop(2560));
    f.display.backend().apply(&extended_resolved()).unwrap();
    let runs = Arc::default();
    let hook = Hook {
        display: f.display.clone(),
        adds_mode,
        runs: Arc::clone(&runs),
    };
    let hooks = Hooks {
        pre_apply: vec!["pre".into()],
        post_apply: Vec::new(),
    };
    f.engine = Engine::new(
        f.dir.path().join("config"),
        f.dir.path().join("state"),
        Settings::default(),
        Box::new(f.clock.clone()),
    )
    .with_hooks(HookExec::new(
        hooks,
        Duration::from_secs(10),
        Box::new(hook),
    ));
    (f, runs)
}

#[test]
fn a_hook_that_adds_the_stored_mode_runs_although_the_preferred_one_is_shown() {
    let (mut f, runs) = shown_with_hook(true);
    let attempt = matching(&mut f);
    let Ok(Matched::Applied { applied, .. }) = attempt.result else {
        panic!("{attempt:?}");
    };
    assert_eq!(*runs.lock().unwrap(), 1);
    assert!(applied.problems.is_empty(), "{:?}", applied.problems);
    let panel = applied.layout.outputs[&connector("eDP-1")];
    assert_eq!(panel.settings().unwrap().mode, mode(2560, 1440).into());
}

#[test]
fn after_hooks_that_add_nothing_the_shown_layout_is_not_applied_again() {
    let (mut f, runs) = shown_with_hook(false);
    let count = f.display.applied().len();
    let attempt = matching(&mut f);
    assert!(
        matches!(attempt.result, Ok(Matched::AlreadyShown { .. })),
        "{attempt:?}"
    );
    assert_eq!(*runs.lock().unwrap(), 1);
    assert_eq!(f.display.applied().len(), count);
}

#[test]
fn a_trial_is_compared_and_reverted_as_resolved_and_warns_when_confirmed() {
    let mut f = fixture(from_another_laptop(2560));
    let before = f.profiles();
    let started = f.trial(desk()).unwrap();
    assert_eq!(started.layout, extended_resolved());
    // The replaced mode is reported when the trial starts, not only when it is confirmed.
    let [replaced] = &started.panel_modes[..] else {
        panic!("{:?}", started.panel_modes);
    };
    assert_eq!(replaced.output.as_str(), "eDP-1");
    assert_eq!(replaced.stored, mode(2560, 1440).into());
    let record = ApplyJournal::new(f.dir.path().join("state"))
        .read()
        .unwrap()
        .unwrap();
    assert_eq!(record.target, extended_resolved());
    let end = f.engine.confirm(&mut f.backend, OPEN).unwrap();
    let TrialEnd::Confirmed(_, problems) = end else {
        panic!("{end:?}");
    };
    assert!(warned(&problems), "{problems:?}");
    assert_eq!(f.profiles(), before);
}

#[test]
fn a_missing_mode_on_another_output_still_fails() {
    let mut layout = extended();
    let mut external = settings(1920, true);
    if let OutputConfig::Enabled(external) = &mut external {
        external.mode = mode(3840, 2160).into();
    }
    layout.outputs.insert(monitor(1), external);
    let mut f = fixture(layout);
    let error = apply_error(f.apply(desk()));
    assert!(
        matches!(&error, ApplyError::Rejected { output: Some(o), .. } if o.as_str() == "DP-1"),
        "{error:?}"
    );
    assert!(f.shows(&laptop_resolved()));
    let attempt = matching(&mut f);
    assert!(attempt.unavailable.is_some(), "{attempt:?}");
    assert!(matches!(attempt.result, Ok(Matched::Unknown { .. })));
    assert!(f.shows(&laptop_resolved()));
}

#[test]
fn a_preferred_mode_that_does_not_fit_fails_cleanly() {
    // The monitor mirrors the panel, which in another size would only cover part of it.
    let mut layout = from_another_laptop(0);
    let mirrored = layout.outputs[&MonitorId::Internal];
    layout.outputs.insert(monitor(1), mirrored);
    let mut f = fixture(layout);
    let explains = |error: &ApplyError| {
        let text = error.to_string();
        assert!(text.contains("does not fit the layout"), "{text}");
    };
    explains(&apply_error(f.apply(desk())));
    explains(&apply_error(f.trial(desk())));
    let attempt = matching(&mut f);
    assert!(
        matches!(&attempt.unavailable, Some(EngineError::Apply { error, .. })
            if error.to_string().contains("does not fit the layout")),
        "{attempt:?}"
    );
    assert!(matches!(attempt.result, Ok(Matched::Unknown { .. })));
    assert!(f.shows(&laptop_resolved()));
    assert!(!f.journal_exists());
}

#[test]
fn only_a_stored_profile_gets_the_preferred_mode() {
    let mut f = Fixture::new(laptop_only());
    apply_error(f.apply(LayoutSource::Layout(from_another_laptop(2560))));
    assert!(f.shows(&laptop_resolved()));
}
