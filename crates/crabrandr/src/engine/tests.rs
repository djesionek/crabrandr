use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use crabrandr_core::{
    backend::{
        ApplyStep,
        fake::{FakeBackend, FakeDisplay, Step},
    },
    config::Config,
    lid::LidState,
    model::{Edid, Mode, MonitorId, OutputSettings, Position, RefreshRate, RequestedMode},
    recovery::JOURNAL_FILE,
    store::{ProfileStore, UnboundLayout},
};

use super::*;
use crate::testutil::TempDir;

/// A clock the test moves by hand.
#[derive(Clone)]
struct ManualClock(Arc<Mutex<Instant>>);

impl ManualClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn advance(&self, secs: u64) {
        *self.0.lock().unwrap() += Duration::from_secs(secs);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

const OPEN: Option<LidReading> = Some(LidReading::Lid(LidState::Open));
const CLOSED: Option<LidReading> = Some(LidReading::Lid(LidState::Closed));

/// A valid EDID base block whose bytes differ per `seed`; manufacturer `DEL`.
fn edid(seed: u8) -> Edid {
    let mut b = vec![0u8; 128];
    b[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    b[8] = 0x10;
    b[9] = 0xac;
    b[12] = seed;
    Edid::new(b)
}

fn monitor(seed: u8) -> MonitorId {
    identify(
        &ConnectorName::new("DP-1"),
        Some(&edid(seed)),
        Some(&mode(1920, 1080)),
        false,
    )
    .id
}

fn connector(name: &str) -> ConnectorName {
    ConnectorName::new(name)
}

fn mode(width: u32, height: u32) -> Mode {
    Mode {
        width,
        height,
        refresh: RefreshRate::from_millihertz(60_000),
        interlaced: false,
    }
}

fn settings(x: i32, primary: bool) -> OutputConfig {
    OutputConfig::Enabled(OutputSettings {
        mode: mode(1920, 1080).into(),
        position: Position { x, y: 0 },
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary,
    })
}

fn output(name: &str, edid: Option<Edid>, current: OutputConfig) -> Output {
    Output {
        connector: connector(name),
        connection: Connection::Connected,
        modes: vec![mode(1280, 720), mode(1920, 1080)],
        preferred_mode: Some(mode(1920, 1080)),
        current,
        edid,
    }
}

/// Laptop panel alone on, external monitor connected but off.
fn laptop_only() -> FakeDisplay {
    FakeDisplay::new([
        output("eDP-1", None, settings(0, true)),
        output("DP-1", Some(edid(1)), OutputConfig::Disabled),
    ])
}

/// Panel left, external monitor right and primary.
fn extended() -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, settings(0, false)),
            (monitor(1), settings(1920, true)),
        ]
        .into(),
    }
}

fn extended_resolved() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (connector("eDP-1"), settings(0, false)),
            (connector("DP-1"), settings(1920, true)),
        ]
        .into(),
    }
}

/// What the laptop showed before.
fn laptop_resolved() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (connector("eDP-1"), settings(0, true)),
            (connector("DP-1"), OutputConfig::Disabled),
        ]
        .into(),
    }
}

#[test]
fn after_a_look_at_an_unchanged_setup_only_a_wholly_dark_screen_is_lit() {
    let dir = TempDir::new();
    let mut engine = Engine::new(
        dir.path().join("config"),
        dir.path().join("state"),
        Settings::default(),
        Box::new(SystemClock),
    );
    // Only the panel is on, behind a closed lid: hidden, but put there on this setup.
    let display = laptop_only();
    let kept = engine
        .rescue_after_look(&mut display.backend(), CLOSED, true)
        .unwrap();
    assert_eq!(kept, None);
    let moved = engine
        .rescue_after_look(&mut display.backend(), CLOSED, false)
        .unwrap()
        .expect("a hidden panel does not count");
    assert_eq!(moved.output, connector("DP-1"));

    let dark = FakeDisplay::new([output("eDP-1", None, OutputConfig::Disabled)]);
    let lit = engine
        .rescue_after_look(&mut dark.backend(), OPEN, true)
        .unwrap()
        .expect("nothing is enabled");
    assert_eq!(lit.output, connector("eDP-1"));
}

struct Fixture {
    dir: TempDir,
    display: FakeDisplay,
    backend: FakeBackend,
    clock: ManualClock,
    engine: Engine,
}

impl Fixture {
    fn new(display: FakeDisplay) -> Self {
        Self::with_settings(display, Settings::default())
    }

    fn with_settings(display: FakeDisplay, settings: Settings) -> Self {
        let dir = TempDir::new();
        let clock = ManualClock::new();
        let engine = Engine::new(
            dir.path().join("config"),
            dir.path().join("state"),
            settings,
            Box::new(clock.clone()),
        );
        Self {
            backend: display.backend(),
            display,
            clock,
            engine,
            dir,
        }
    }

    fn store(&self) -> ProfileStore {
        ProfileStore::new(self.dir.path().join("config"))
    }

    fn journal_exists(&self) -> bool {
        self.dir.path().join("state").join(JOURNAL_FILE).exists()
    }

    fn shows(&self, layout: &ResolvedLayout) -> bool {
        recovery::shows(&self.backend.query().unwrap(), layout)
    }

    fn apply(&mut self, source: LayoutSource) -> Result<Applied, EngineError> {
        self.engine.apply(&mut self.backend, &request(source))
    }

    fn trial(&mut self, source: LayoutSource) -> Result<TrialStarted, EngineError> {
        self.engine.trial_apply(&mut self.backend, &request(source))
    }

    fn profiles(&self) -> Vec<Profile> {
        let listing = self.store().profiles().list().unwrap();
        assert!(listing.problems.is_empty());
        listing.items.into_iter().map(|s| s.value).collect()
    }

    fn fingerprint(&self) -> Fingerprint {
        fingerprint(&self.backend.query().unwrap(), OPEN, true)
            .unwrap()
            .0
            .fingerprint
    }

    /// Restarts the process: a new engine on the same directories and a new connection.
    fn restart(&mut self) {
        self.backend = self.display.backend();
        self.engine = Engine::new(
            self.dir.path().join("config"),
            self.dir.path().join("state"),
            Settings::default(),
            Box::new(self.clock.clone()),
        );
    }
}

fn request(source: LayoutSource) -> ApplyRequest {
    ApplyRequest {
        source,
        save: true,
        lid: OPEN,
        expect: None,
    }
}

/// A revert whose record was removed.
fn reverted(reason: RevertReason) -> TrialEnd {
    TrialEnd::Reverted {
        reason,
        record_problem: None,
    }
}

fn apply_error(result: Result<impl std::fmt::Debug, EngineError>) -> ApplyError {
    match result {
        Err(EngineError::Apply { error, .. }) => error,
        other => panic!("expected an apply error, got {other:?}"),
    }
}

// --- Apply: resolve, validate, apply, save ---------------------------------------------

#[test]
fn an_ad_hoc_layout_is_resolved_applied_and_saved_as_a_new_profile() {
    let mut f = Fixture::new(laptop_only());
    let applied = f.apply(LayoutSource::Layout(extended())).unwrap();

    assert_eq!(applied.layout, extended_resolved());
    assert_eq!(f.display.applied(), vec![extended_resolved()]);
    assert!(f.shows(&extended_resolved()));
    assert_eq!(applied.saved, SaveResult::Created("laptop+del-0000".into()));
    assert_eq!(applied.fingerprint, f.fingerprint());
    let profiles = f.profiles();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].name, "laptop+del-0000");
    assert_eq!(profiles[0].fingerprint, f.fingerprint());
    assert_eq!(profiles[0].layout, extended());
    assert!(!f.journal_exists());
    assert_eq!(applied.problems, []);
}

#[test]
fn a_profile_follows_its_monitor_to_another_connector() {
    // The external monitor is on DP-3 now; the profile names it by EDID only.
    let display = FakeDisplay::new([
        output("eDP-1", None, settings(0, true)),
        output("DP-3", Some(edid(1)), OutputConfig::Disabled),
    ]);
    let mut f = Fixture::new(display);
    f.store()
        .profiles()
        .create(Profile {
            name: "desk".into(),
            fingerprint: Fingerprint::new("elsewhere"),
            layout: extended(),
            hooks: Hooks::default(),
        })
        .unwrap();

    let applied = f.apply(LayoutSource::Profile("desk".into())).unwrap();
    let on_dp3 = ResolvedLayout {
        outputs: [
            (connector("eDP-1"), settings(0, false)),
            (connector("DP-3"), settings(1920, true)),
        ]
        .into(),
    };
    assert_eq!(applied.layout, on_dp3);
    assert_eq!(f.display.applied(), vec![on_dp3]);
}

#[test]
fn applying_the_profile_of_this_setup_writes_nothing() {
    let mut f = Fixture::new(laptop_only());
    let fingerprint = f.fingerprint();
    f.store()
        .profiles()
        .create(Profile {
            name: "desk".into(),
            fingerprint,
            layout: extended(),
            hooks: Hooks::default(),
        })
        .unwrap();
    let before = fs::read_to_string(f.dir.path().join("config/profiles/desk.toml")).unwrap();

    let applied = f.apply(LayoutSource::Profile("desk".into())).unwrap();
    assert_eq!(applied.saved, SaveResult::Unchanged("desk".into()));
    let after = fs::read_to_string(f.dir.path().join("config/profiles/desk.toml")).unwrap();
    assert_eq!(before, after);
}

#[test]
fn an_apply_replaces_the_layout_of_the_profile_for_this_setup() {
    let mut f = Fixture::new(laptop_only());
    let fingerprint = f.fingerprint();
    let hooks = Hooks {
        pre_apply: vec![],
        post_apply: vec!["notify-send docked".into()],
    };
    f.store()
        .profiles()
        .create(Profile {
            name: "desk".into(),
            fingerprint: fingerprint.clone(),
            layout: Layout {
                outputs: [(MonitorId::Internal, settings(0, true))].into(),
            },
            hooks: hooks.clone(),
        })
        .unwrap();
    // A comment in the file survives the rewrite (R-PROF-5).
    let path = f.dir.path().join("config/profiles/desk.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("# my desk\n{text}")).unwrap();

    let applied = f.apply(LayoutSource::Layout(extended())).unwrap();
    assert_eq!(applied.saved, SaveResult::Replaced("desk".into()));
    let profiles = f.profiles();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].layout, extended());
    assert_eq!(profiles[0].hooks, hooks);
    assert_eq!(profiles[0].fingerprint, fingerprint);
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .starts_with("# my desk\n")
    );
}

#[test]
fn a_profile_of_another_setup_is_saved_for_this_one() {
    let mut f = Fixture::new(laptop_only());
    f.store()
        .profiles()
        .create(Profile {
            name: "desk".into(),
            fingerprint: Fingerprint::new("lid-closed"),
            layout: extended(),
            hooks: Hooks::default(),
        })
        .unwrap();
    let applied = f.apply(LayoutSource::Profile("desk".into())).unwrap();
    assert_eq!(applied.saved, SaveResult::Created("laptop+del-0000".into()));
    assert_eq!(f.profiles().len(), 2);
}

#[test]
fn an_unbound_layout_can_be_applied() {
    let mut f = Fixture::new(laptop_only());
    f.store()
        .layouts()
        .create(UnboundLayout {
            name: "imported".into(),
            layout: extended(),
        })
        .unwrap();
    let applied = f.apply(LayoutSource::Unbound("imported".into())).unwrap();
    assert_eq!(applied.layout, extended_resolved());
    assert!(matches!(applied.saved, SaveResult::Created(_)));
}

#[test]
fn nothing_is_saved_with_no_save_or_without_auto_save() {
    let mut f = Fixture::new(laptop_only());
    let mut no_save = request(LayoutSource::Layout(extended()));
    no_save.save = false;
    let applied = f.engine.apply(&mut f.backend, &no_save).unwrap();
    assert_eq!(applied.saved, SaveResult::Off);
    assert!(f.profiles().is_empty());

    let off = Settings {
        auto_save: false,
        ..Settings::default()
    };
    let mut f = Fixture::with_settings(laptop_only(), off);
    let applied = f.apply(LayoutSource::Layout(extended())).unwrap();
    assert_eq!(applied.saved, SaveResult::Off);
    assert!(f.shows(&extended_resolved()));
    assert!(f.profiles().is_empty());
}

#[test]
fn the_lid_state_is_part_of_the_saved_fingerprint() {
    let mut f = Fixture::new(laptop_only());
    let mut closed = request(LayoutSource::Layout(extended()));
    closed.lid = Some(LidReading::Lid(LidState::Closed));
    let applied = f.engine.apply(&mut f.backend, &closed).unwrap();
    assert_ne!(applied.fingerprint, f.fingerprint());
    assert_eq!(f.profiles()[0].fingerprint, applied.fingerprint);
}

// --- Apply: failures --------------------------------------------------------------------

#[test]
fn a_missing_profile_changes_nothing() {
    let mut f = Fixture::new(laptop_only());
    let error = f.apply(LayoutSource::Profile("nope".into())).unwrap_err();
    assert!(
        matches!(error, EngineError::Source(StoreError::NotFound(_))),
        "{error:?}"
    );
    assert!(f.display.applied().is_empty());
}

#[test]
fn a_layout_for_monitors_not_connected_is_not_applied() {
    let mut f = Fixture::new(laptop_only());
    let mut other = extended();
    other.outputs.insert(monitor(2), settings(3840, false));
    let error = f.apply(LayoutSource::Layout(other)).unwrap_err();
    assert!(
        matches!(error, EngineError::Resolve(ResolveError::MonitorNotConnected(ref m)) if *m == monitor(2)),
        "{error:?}"
    );
    assert!(f.display.applied().is_empty());
    assert!(!f.journal_exists());
}

#[test]
fn an_invalid_layout_is_rejected_before_anything_changes() {
    let mut f = Fixture::new(laptop_only());
    let two_primaries = Layout {
        outputs: [
            (MonitorId::Internal, settings(0, true)),
            (monitor(1), settings(1920, true)),
        ]
        .into(),
    };
    let error = apply_error(f.apply(LayoutSource::Layout(two_primaries)));
    assert!(
        matches!(error, ApplyError::Rejected { output: Some(ref o), .. } if *o == connector("eDP-1")),
        "{error:?}"
    );

    let all_off = Layout {
        outputs: [(MonitorId::Internal, OutputConfig::Disabled)].into(),
    };
    let error = apply_error(f.apply(LayoutSource::Layout(all_off)));
    assert_eq!(error, ApplyError::NoEnabledOutput);
    assert!(f.display.applied().is_empty());
    assert!(f.shows(&laptop_resolved()));
    assert!(!f.journal_exists());
    assert!(f.profiles().is_empty());
}

#[test]
fn a_layout_the_backend_rejects_is_not_saved() {
    let mut f = Fixture::new(laptop_only());
    let mut too_big = extended();
    if let Some(OutputConfig::Enabled(s)) = too_big.outputs.get_mut(&monitor(1)) {
        s.mode = RequestedMode {
            width: 3840,
            height: 2160,
            refresh: None,
            interlaced: false,
        };
    }
    let error = apply_error(f.apply(LayoutSource::Layout(too_big)));
    assert!(matches!(error, ApplyError::Rejected { .. }), "{error:?}");
    assert!(f.shows(&laptop_resolved()));
    assert!(!f.journal_exists());
    assert!(f.profiles().is_empty());
}

#[test]
fn a_failed_step_is_rolled_back_and_not_saved() {
    let mut f = Fixture::new(laptop_only());
    f.display.fail_apply_at(
        Step::on(connector("DP-1"), ApplyStep::Configure),
        "bad match",
    );
    let error = apply_error(f.apply(LayoutSource::Layout(extended())));
    assert!(matches!(error, ApplyError::StepFailed { .. }), "{error:?}");
    assert!(f.shows(&laptop_resolved()));
    assert!(!f.journal_exists());
    assert!(f.profiles().is_empty());
}

#[test]
fn a_failed_rollback_is_recovered_at_once() {
    let mut f = Fixture::new(laptop_only());
    f.display
        .fail_apply_at(Step::on(connector("DP-1"), ApplyStep::Primary), "bad match");
    f.display.fail_rollback("gone wrong");
    let error = f.apply(LayoutSource::Layout(extended())).unwrap_err();
    let EngineError::Apply {
        error: ApplyError::RollbackFailed { .. },
        recovery: Some(recovery),
        record_problem: None,
    } = error
    else {
        panic!("expected a failed rollback with recovery, got {error:?}");
    };
    let report = (*recovery).unwrap();
    assert_eq!(report.record, Some(RecordOutcome::Reapplied(Ok(()))));
    assert_eq!(report.rescue, None);
    assert!(f.shows(&laptop_resolved()));
    assert!(!f.journal_exists());
    assert!(f.profiles().is_empty());
}

#[test]
fn a_connection_lost_during_an_apply_is_recovered_with_a_new_backend() {
    let mut f = Fixture::new(laptop_only());
    // Lost after the external monitor was configured, before it became primary: neither
    // layout is on screen.
    f.display
        .drop_connection_at(Step::on(connector("DP-1"), ApplyStep::Primary));
    let error = apply_error(f.apply(LayoutSource::Layout(extended())));
    assert!(matches!(
        error,
        ApplyError::Backend(BackendError::ConnectionLost(_))
    ));
    assert!(f.journal_exists(), "the record stays for the next recovery");
    assert!(f.profiles().is_empty());

    f.restart();
    assert!(!f.shows(&laptop_resolved()));
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert_eq!(report.record, Some(RecordOutcome::Reapplied(Ok(()))));
    assert_eq!(report.rescue, None);
    assert!(f.shows(&laptop_resolved()));
    assert!(!f.journal_exists());
}

#[test]
fn the_copy_of_a_lost_record_is_written_back_before_it_is_applied() {
    let mut f = Fixture::new(laptop_only());
    let started = f.trial(LayoutSource::Layout(extended())).unwrap();
    let kept = ApplyRecord {
        kind: RecordKind::Trial,
        previous: started.previous,
        target: started.layout,
    };
    f.engine.journal.remove().unwrap();
    // Lost while the copy is applied: the next start has only what is on disk.
    let step = f.display.steps(&laptop_resolved())[0].clone();
    f.display.drop_connection_at(step);
    let error = apply_error(
        f.engine
            .recover_trial(&mut f.backend, OPEN, &kept)
            .map(drop),
    );
    assert!(matches!(
        error,
        ApplyError::Backend(BackendError::ConnectionLost(_))
    ));
    assert_eq!(f.engine.journal.read().unwrap(), Some(kept));
}

#[test]
fn a_query_failure_changes_nothing() {
    let mut f = Fixture::new(laptop_only());
    f.display.drop_connection();
    let error = f.apply(LayoutSource::Layout(extended())).unwrap_err();
    assert!(matches!(error, EngineError::Query(_)), "{error:?}");
    assert!(!f.journal_exists());
}

#[test]
fn a_record_that_cannot_be_written_stops_the_apply() {
    let mut f = Fixture::new(laptop_only());
    // A file where the state directory should be.
    fs::write(f.dir.path().join("state"), "").unwrap();
    let error = f.apply(LayoutSource::Layout(extended())).unwrap_err();
    assert!(matches!(error, EngineError::Journal(_)), "{error:?}");
    assert!(f.display.applied().is_empty());
}

// --- Trial apply ------------------------------------------------------------------------

#[test]
fn a_trial_is_saved_only_once_confirmed() {
    let mut f = Fixture::new(laptop_only());
    let started = f.trial(LayoutSource::Layout(extended())).unwrap();
    assert_eq!(started.layout, extended_resolved());
    assert_eq!(started.deadline, f.clock.now() + Duration::from_secs(15));
    assert_eq!(f.engine.trial_deadline(), Some(started.deadline));
    assert!(f.shows(&extended_resolved()));
    assert!(f.profiles().is_empty());
    assert!(f.journal_exists(), "an unconfirmed trial keeps its record");

    f.clock.advance(14);
    let end = f.engine.confirm(&mut f.backend, OPEN).unwrap();
    assert_eq!(
        end,
        TrialEnd::Confirmed(SaveResult::Created("laptop+del-0000".into()), vec![])
    );
    assert!(f.shows(&extended_resolved()));
    assert_eq!(f.profiles()[0].layout, extended());
    assert!(!f.journal_exists());
    assert_eq!(f.engine.trial_deadline(), None);
}

#[test]
fn a_trial_can_be_reverted() {
    let mut f = Fixture::new(laptop_only());
    f.trial(LayoutSource::Layout(extended())).unwrap();
    let end = f.engine.revert(&mut f.backend, OPEN).unwrap();
    assert_eq!(end, reverted(RevertReason::Requested));
    assert!(f.shows(&laptop_resolved()));
    assert!(f.profiles().is_empty());
    assert!(!f.journal_exists());
    assert_eq!(f.engine.trial_deadline(), None);
}

#[test]
fn a_trial_is_reverted_when_the_timeout_passes() {
    let mut f = Fixture::new(laptop_only());
    f.trial(LayoutSource::Layout(extended())).unwrap();
    f.clock.advance(14);
    assert_eq!(f.engine.poll(&mut f.backend, OPEN).unwrap(), None);
    assert!(f.shows(&extended_resolved()));

    f.clock.advance(1);
    let end = f.engine.poll(&mut f.backend, OPEN).unwrap();
    assert_eq!(end, Some(reverted(RevertReason::Expired)));
    assert!(f.shows(&laptop_resolved()));
    assert!(f.profiles().is_empty());
    assert!(!f.journal_exists());
    assert_eq!(f.engine.poll(&mut f.backend, OPEN).unwrap(), None);
}

#[test]
fn a_late_confirmation_reverts() {
    let mut f = Fixture::new(laptop_only());
    f.trial(LayoutSource::Layout(extended())).unwrap();
    f.clock.advance(15);
    let end = f.engine.confirm(&mut f.backend, OPEN).unwrap();
    assert_eq!(end, reverted(RevertReason::Expired));
    assert!(f.shows(&laptop_resolved()));
    assert!(f.profiles().is_empty());
}

#[test]
fn the_confirm_timeout_comes_from_the_config_and_is_at_least_a_second() {
    let mut config = Config {
        confirm_timeout_s: 5,
        ..Config::default()
    };
    let mut f = Fixture::with_settings(laptop_only(), Settings::from_config(&config));
    let started = f.trial(LayoutSource::Layout(extended())).unwrap();
    assert_eq!(started.deadline, f.clock.now() + Duration::from_secs(5));

    config.confirm_timeout_s = 0;
    let mut f = Fixture::with_settings(laptop_only(), Settings::from_config(&config));
    let started = f.trial(LayoutSource::Layout(extended())).unwrap();
    assert_eq!(started.deadline, f.clock.now() + MIN_CONFIRM_TIMEOUT);
}

#[test]
fn only_one_trial_runs_and_no_apply_runs_beside_it() {
    let mut f = Fixture::new(laptop_only());
    f.trial(LayoutSource::Layout(extended())).unwrap();
    let laptop = Layout {
        outputs: [(MonitorId::Internal, settings(0, true))].into(),
    };
    assert!(matches!(
        f.trial(LayoutSource::Layout(laptop.clone())),
        Err(EngineError::TrialInProgress)
    ));
    assert!(matches!(
        f.apply(LayoutSource::Layout(laptop)),
        Err(EngineError::TrialInProgress)
    ));
    assert_eq!(f.display.applied().len(), 1);
}

#[test]
fn ending_a_trial_that_is_not_running_is_refused() {
    let mut f = Fixture::new(laptop_only());
    assert!(matches!(
        f.engine.confirm(&mut f.backend, OPEN),
        Err(EngineError::NoTrial)
    ));
    assert!(matches!(
        f.engine.revert(&mut f.backend, OPEN),
        Err(EngineError::NoTrial)
    ));
    assert_eq!(f.engine.poll(&mut f.backend, OPEN).unwrap(), None);
}

#[test]
fn a_failed_trial_apply_starts_no_trial() {
    let mut f = Fixture::new(laptop_only());
    f.display.fail_apply_at(
        Step::on(connector("DP-1"), ApplyStep::Configure),
        "bad match",
    );
    let error = apply_error(f.trial(LayoutSource::Layout(extended())));
    assert!(matches!(error, ApplyError::StepFailed { .. }));
    assert_eq!(f.engine.trial_deadline(), None);
    assert!(!f.journal_exists());
}

#[test]
fn a_failed_revert_ends_the_trial_and_says_so() {
    let mut f = Fixture::new(laptop_only());
    f.trial(LayoutSource::Layout(extended())).unwrap();
    f.display.fail_apply_at(
        Step::on(connector("eDP-1"), ApplyStep::Primary),
        "bad match",
    );
    let error = apply_error(f.engine.revert(&mut f.backend, OPEN));
    assert!(matches!(error, ApplyError::StepFailed { .. }));
    // The step failed and was rolled back: the trial layout is still on screen, unsaved.
    assert!(f.shows(&extended_resolved()));
    assert_eq!(f.engine.trial_deadline(), None);
    assert!(!f.journal_exists());
    assert!(f.profiles().is_empty());
}

#[test]
fn a_trial_cut_short_by_a_crash_is_taken_back_at_the_next_start() {
    let mut f = Fixture::new(laptop_only());
    f.trial(LayoutSource::Layout(extended())).unwrap();
    // The process dies with the trial running.
    f.restart();
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert_eq!(report.record, Some(RecordOutcome::Reapplied(Ok(()))));
    assert!(f.shows(&laptop_resolved()));
    assert!(!f.journal_exists());
    assert!(f.profiles().is_empty());
}

// --- Recovery at start -----------------------------------------------------------------

#[test]
fn recovery_without_a_record_on_a_lit_screen_does_nothing() {
    let mut f = Fixture::new(laptop_only());
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert_eq!(report, RecoveryReport::default());
    assert!(f.display.applied().is_empty());
}

fn leave_record(f: &Fixture, kind: RecordKind) {
    ApplyJournal::new(f.dir.path().join("state"))
        .write(&ApplyRecord {
            kind,
            previous: laptop_resolved(),
            target: extended_resolved(),
        })
        .unwrap();
}

#[test]
fn a_record_whose_target_is_on_screen_is_dropped() {
    let mut f = Fixture::new(laptop_only());
    f.backend.apply(&extended_resolved()).unwrap();
    leave_record(&f, RecordKind::Apply);
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert_eq!(report.record, Some(RecordOutcome::TargetShown));
    assert_eq!(f.display.applied().len(), 1);
    assert!(f.shows(&extended_resolved()));
    assert!(!f.journal_exists());
}

#[test]
fn a_record_whose_previous_layout_is_on_screen_is_dropped() {
    let mut f = Fixture::new(laptop_only());
    leave_record(&f, RecordKind::Apply);
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert_eq!(report.record, Some(RecordOutcome::PreviousShown));
    assert!(f.display.applied().is_empty());
    assert!(!f.journal_exists());
}

#[test]
fn an_unreadable_record_is_removed_and_reported() {
    let mut f = Fixture::new(laptop_only());
    fs::create_dir_all(f.dir.path().join("state")).unwrap();
    fs::write(f.dir.path().join("state").join(JOURNAL_FILE), "garbage [").unwrap();
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert!(matches!(report.record, Some(RecordOutcome::Unreadable(_))));
    assert!(!f.journal_exists());
    assert!(f.display.applied().is_empty());
}

#[test]
fn a_failed_reapply_keeps_the_record_only_when_the_screen_is_unknown() {
    let mut f = Fixture::new(laptop_only());
    f.backend.apply(&extended_resolved()).unwrap();
    // Neither layout is on screen: the external monitor moved.
    let mut moved = extended_resolved();
    moved
        .outputs
        .insert(connector("DP-1"), settings(1921, true));
    f.backend.apply(&moved).unwrap();
    leave_record(&f, RecordKind::Apply);

    f.display.fail_apply_at(
        Step::on(connector("eDP-1"), ApplyStep::Primary),
        "bad match",
    );
    f.display.fail_rollback("still bad");
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert!(matches!(
        report.record,
        Some(RecordOutcome::Reapplied(Err(
            ApplyError::RollbackFailed { .. }
        )))
    ));
    assert!(f.journal_exists());

    // The next recovery gets through and removes it.
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert_eq!(report.record, Some(RecordOutcome::Reapplied(Ok(()))));
    assert!(f.shows(&laptop_resolved()));
    assert!(!f.journal_exists());
}

#[test]
fn a_dark_screen_gets_the_internal_panel_back() {
    let display = FakeDisplay::new([
        output("DP-1", Some(edid(1)), OutputConfig::Disabled),
        output("eDP-1", None, OutputConfig::Disabled),
    ]);
    let mut f = Fixture::new(display);
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert_eq!(report.record, None);
    assert_eq!(
        report.rescue,
        Some(Rescue {
            output: connector("eDP-1"),
            result: Ok(()),
        })
    );
    let lit = ResolvedLayout {
        outputs: [(connector("eDP-1"), settings(0, true))].into(),
    };
    assert!(f.shows(&lit));
}

#[test]
fn a_dark_screen_without_a_panel_gets_the_first_connected_output() {
    let display = FakeDisplay::new([
        output("HDMI-1", Some(edid(2)), OutputConfig::Disabled),
        output("DP-2", Some(edid(1)), OutputConfig::Disabled),
    ]);
    let mut f = Fixture::new(display);
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert_eq!(report.rescue.map(|r| r.output), Some(connector("DP-2")));
    assert!(f.shows(&ResolvedLayout {
        outputs: [(connector("DP-2"), settings(0, true))].into(),
    }));
}

#[test]
fn a_reapplied_layout_that_leaves_the_screen_dark_is_rescued() {
    // The layout before had nothing on; the apply was cut short.
    let display = FakeDisplay::new([
        output("eDP-1", None, OutputConfig::Disabled),
        output("DP-1", Some(edid(1)), OutputConfig::Disabled),
    ]);
    let mut f = Fixture::new(display);
    ApplyJournal::new(f.dir.path().join("state"))
        .write(&ApplyRecord {
            kind: RecordKind::Apply,
            previous: ResolvedLayout {
                outputs: [
                    (connector("eDP-1"), OutputConfig::Disabled),
                    (connector("DP-1"), OutputConfig::Disabled),
                ]
                .into(),
            },
            target: extended_resolved(),
        })
        .unwrap();
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    // The layout before is what the screen shows: dark. The rescue lights the panel.
    assert_eq!(report.record, Some(RecordOutcome::PreviousShown));
    assert_eq!(report.rescue.map(|r| r.output), Some(connector("eDP-1")));
    assert!(!f.journal_exists());
}

// --- Review follow-ups: failed reverts and re-applies, the lid, cleanup warnings --------

/// External monitor alone on, panel connected but off.
fn external_only_display() -> FakeDisplay {
    FakeDisplay::new([
        output("eDP-1", None, OutputConfig::Disabled),
        output("DP-1", Some(edid(1)), settings(0, true)),
    ])
}

fn lit_panel() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [(connector("eDP-1"), settings(0, true))].into(),
    }
}

fn rescue_of(error: EngineError) -> (ApplyError, Option<Rescue>) {
    let EngineError::Apply {
        error,
        recovery: Some(recovery),
        record_problem: None,
    } = error
    else {
        panic!("expected an apply error with a recovery report, got {error:?}");
    };
    let report = (*recovery).unwrap();
    assert_eq!(report.record, None);
    (error, report.rescue)
}

#[test]
fn a_monitor_unplugged_during_a_trial_leaves_a_lit_output_after_the_timeout() {
    let mut f = Fixture::new(external_only_display());
    // The trial keeps the panel off and gives the external monitor another mode.
    let mut small = settings(0, true);
    if let OutputConfig::Enabled(s) = &mut small {
        s.mode = mode(1280, 720).into();
    }
    let trial = Layout {
        outputs: [
            (MonitorId::Internal, OutputConfig::Disabled),
            (monitor(1), small),
        ]
        .into(),
    };
    f.trial(LayoutSource::Layout(trial)).unwrap();
    // The only lit monitor goes away: no connected output is on.
    f.display.disconnect(&connector("DP-1"));

    f.clock.advance(15);
    let error = f.engine.poll(&mut f.backend, OPEN).unwrap_err();
    let (error, rescue) = rescue_of(error);
    // The layout before needs DP-1, which is gone.
    assert!(
        matches!(error, ApplyError::Rejected { output: Some(ref o), .. } if *o == connector("DP-1")),
        "{error:?}"
    );
    assert_eq!(
        rescue,
        Some(Rescue {
            output: connector("eDP-1"),
            result: Ok(()),
        })
    );
    assert!(f.shows(&lit_panel()));
    assert_eq!(f.engine.trial_deadline(), None);
    assert!(!f.journal_exists());
    assert!(f.profiles().is_empty());
}

#[test]
fn a_failed_revert_on_a_lit_screen_switches_nothing_on() {
    let mut f = Fixture::new(laptop_only());
    f.trial(LayoutSource::Layout(extended())).unwrap();
    f.display.fail_apply_at(
        Step::on(connector("eDP-1"), ApplyStep::Primary),
        "bad match",
    );
    let (error, rescue) = rescue_of(f.engine.revert(&mut f.backend, OPEN).unwrap_err());
    assert!(matches!(error, ApplyError::StepFailed { .. }));
    assert_eq!(rescue, None);
    assert!(f.shows(&extended_resolved()));
}

#[test]
fn a_failed_reapply_at_start_is_followed_by_the_rescue() {
    // Cut short with the external monitor moved; then it was unplugged.
    let display = FakeDisplay::new([
        output("eDP-1", None, OutputConfig::Disabled),
        output("DP-1", Some(edid(1)), settings(1920, true)),
    ]);
    let mut f = Fixture::new(display);
    ApplyJournal::new(f.dir.path().join("state"))
        .write(&ApplyRecord {
            kind: RecordKind::Apply,
            previous: ResolvedLayout {
                outputs: [
                    (connector("eDP-1"), OutputConfig::Disabled),
                    (connector("DP-1"), settings(0, true)),
                ]
                .into(),
            },
            target: extended_resolved(),
        })
        .unwrap();
    f.display.disconnect(&connector("DP-1"));

    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert!(
        matches!(
            report.record,
            Some(RecordOutcome::Reapplied(Err(ApplyError::Rejected { .. })))
        ),
        "{report:?}"
    );
    assert_eq!(report.rescue.map(|r| r.result), Some(Ok(())));
    assert!(f.shows(&lit_panel()));
    // Nothing changed by the failed re-apply: the screen is known, the record is gone.
    assert!(!f.journal_exists());
}

#[test]
fn a_dark_screen_with_the_lid_closed_gets_the_external_output() {
    let display = FakeDisplay::new([
        output("eDP-1", None, OutputConfig::Disabled),
        output("DP-1", Some(edid(1)), OutputConfig::Disabled),
    ]);
    let mut f = Fixture::new(display);
    let report = f.engine.recover(&mut f.backend, CLOSED).unwrap();
    assert_eq!(report.rescue.map(|r| r.output), Some(connector("DP-1")));
    assert!(f.shows(&ResolvedLayout {
        outputs: [(connector("DP-1"), settings(0, true))].into(),
    }));

    // An unknown lid counts as open: the panel.
    let display = FakeDisplay::new([
        output("eDP-1", None, OutputConfig::Disabled),
        output("DP-1", Some(edid(1)), OutputConfig::Disabled),
    ]);
    let mut f = Fixture::new(display);
    let report = f.engine.recover(&mut f.backend, None).unwrap();
    assert_eq!(report.rescue.map(|r| r.output), Some(connector("eDP-1")));
}

/// A backend that, while applying, puts a directory where the record file is, so the
/// engine cannot remove the record afterwards.
struct RecordBlocker {
    inner: FakeBackend,
    record: PathBuf,
}

impl DisplayBackend for RecordBlocker {
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        self.inner.query()
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        fs::remove_file(&self.record).unwrap();
        fs::create_dir_all(self.record.join("blocked")).unwrap();
        self.inner.apply(layout)
    }

    fn subscribe(&self) -> Result<crabrandr_core::backend::EventReceiver, BackendError> {
        self.inner.subscribe()
    }
}

#[test]
fn a_record_that_cannot_be_removed_after_an_apply_is_a_warning_and_the_layout_is_saved() {
    let f = Fixture::new(laptop_only());
    let mut blocker = RecordBlocker {
        inner: f.display.backend(),
        record: f.dir.path().join("state").join(JOURNAL_FILE),
    };
    let mut engine = Engine::new(
        f.dir.path().join("config"),
        f.dir.path().join("state"),
        Settings::default(),
        Box::new(f.clock.clone()),
    );
    let applied = engine
        .apply(&mut blocker, &request(LayoutSource::Layout(extended())))
        .unwrap();
    assert!(
        matches!(applied.problems.as_slice(), [RecordProblem::NotRemoved(_)]),
        "{applied:?}"
    );
    assert_eq!(applied.saved, SaveResult::Created("laptop+del-0000".into()));
    assert_eq!(f.profiles()[0].layout, extended());
    assert!(f.shows(&extended_resolved()));
}

#[test]
fn an_unreadable_profile_file_lets_the_apply_through_but_stops_the_save() {
    let mut f = Fixture::new(laptop_only());
    let dir = f.dir.path().join("config").join("profiles");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("broken.toml"), "this is not a profile").unwrap();
    let mut backend = f.display.backend();
    let applied = f
        .engine
        .apply(&mut backend, &request(LayoutSource::Layout(extended())))
        .unwrap();
    assert!(f.shows(&extended_resolved()), "the layout was applied");
    assert_eq!(applied.saved, SaveResult::Off);
    let [RecordProblem::NotSaved(files)] = applied.problems.as_slice() else {
        panic!("{applied:?}");
    };
    assert!(files.contains("broken.toml"), "{files}");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "nothing was saved");
}

#[test]
fn a_skipped_save_and_a_record_problem_are_both_reported() {
    let f = Fixture::new(laptop_only());
    let dir = f.dir.path().join("config").join("profiles");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("broken.toml"), "this is not a profile").unwrap();
    let mut blocker = RecordBlocker {
        inner: f.display.backend(),
        record: f.dir.path().join("state").join(JOURNAL_FILE),
    };
    let mut engine = Engine::new(
        f.dir.path().join("config"),
        f.dir.path().join("state"),
        Settings::default(),
        Box::new(f.clock.clone()),
    );
    let applied = engine
        .apply(&mut blocker, &request(LayoutSource::Layout(extended())))
        .unwrap();
    assert!(
        matches!(
            applied.problems.as_slice(),
            [RecordProblem::NotRemoved(_), RecordProblem::NotSaved(_)]
        ),
        "{applied:?}"
    );
}

#[test]
fn confirming_a_trial_reports_a_skipped_save() {
    let mut f = Fixture::new(laptop_only());
    let dir = f.dir.path().join("config").join("profiles");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("broken.toml"), "this is not a profile").unwrap();
    f.trial(LayoutSource::Layout(extended())).unwrap();
    let end = f.engine.confirm(&mut f.backend, OPEN).unwrap();
    let TrialEnd::Confirmed(saved, problems) = end else {
        panic!("{end:?}");
    };
    assert_eq!(saved, SaveResult::Off);
    assert!(
        matches!(problems.as_slice(), [RecordProblem::NotSaved(files)] if files.contains("broken.toml")),
        "{problems:?}"
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "nothing was saved");
}

// --- Second review: record problems never skip the rescue; a panel behind a closed lid --

/// Puts a directory where the record file is, so it can be neither read nor removed.
fn block_record(f: &Fixture) {
    let record = f.dir.path().join("state").join(JOURNAL_FILE);
    let _ = fs::remove_file(&record);
    fs::create_dir_all(record.join("blocked")).unwrap();
}

/// Panel connected and off, DP-1 lit and primary, HDMI-1 connected and off.
fn two_externals_display() -> FakeDisplay {
    FakeDisplay::new([
        output("eDP-1", None, OutputConfig::Disabled),
        output("DP-1", Some(edid(1)), settings(0, true)),
        output("HDMI-1", Some(edid(2)), OutputConfig::Disabled),
    ])
}

/// The panel alone; every other connected monitor off.
fn panel_only() -> Layout {
    Layout {
        outputs: [(MonitorId::Internal, settings(0, true))].into(),
    }
}

/// Whether someone can see a lit output: an enabled connected output, but not a panel
/// behind a closed lid while an external output could be lit instead. Written apart from
/// the rescue rule on purpose.
fn lit_for_user(outputs: &[Output], lid: Option<LidReading>) -> bool {
    let closed = lid == CLOSED;
    let connected: Vec<&Output> = outputs
        .iter()
        .filter(|o| o.connection == Connection::Connected)
        .collect();
    let external = connected
        .iter()
        .any(|o| !o.connector.is_internal() && !o.modes.is_empty());
    connected
        .iter()
        .any(|o| o.current.is_enabled() && !(closed && external && o.connector.is_internal()))
}

#[test]
fn a_failed_revert_whose_record_cannot_be_removed_still_lights_an_output() {
    let mut f = Fixture::new(external_only_display());
    let mut small = settings(0, true);
    if let OutputConfig::Enabled(s) = &mut small {
        s.mode = mode(1280, 720).into();
    }
    let trial = Layout {
        outputs: [
            (MonitorId::Internal, OutputConfig::Disabled),
            (monitor(1), small),
        ]
        .into(),
    };
    f.trial(LayoutSource::Layout(trial)).unwrap();
    f.display.disconnect(&connector("DP-1"));
    block_record(&f);

    let error = f.engine.revert(&mut f.backend, OPEN).unwrap_err();
    let EngineError::Apply {
        error,
        recovery: Some(recovery),
        record_problem,
    } = error
    else {
        panic!("expected an apply error with a recovery report, got {error:?}");
    };
    assert!(matches!(error, ApplyError::Rejected { .. }), "{error:?}");
    assert!(matches!(record_problem, Some(RecordProblem::NotRemoved(_))));
    let rescue = (*recovery).unwrap().rescue;
    assert_eq!(rescue.map(|r| r.output), Some(connector("eDP-1")));
    assert!(f.shows(&lit_panel()));
    assert_eq!(f.engine.trial_deadline(), None);
}

#[test]
fn a_record_that_cannot_be_read_at_start_does_not_stop_the_rescue() {
    let display = FakeDisplay::new([
        output("eDP-1", None, OutputConfig::Disabled),
        output("DP-1", Some(edid(1)), OutputConfig::Disabled),
    ]);
    let mut f = Fixture::new(display);
    block_record(&f);
    let report = f.engine.recover(&mut f.backend, OPEN).unwrap();
    assert_eq!(report.record, None);
    assert!(
        matches!(report.record_problem, Some(RecordProblem::NotRead(_))),
        "{report:?}"
    );
    assert_eq!(report.rescue.map(|r| r.output), Some(connector("eDP-1")));
    assert!(f.shows(&lit_panel()));
}

#[test]
fn a_record_that_cannot_be_removed_does_not_hide_the_apply_error() {
    let f = Fixture::new(laptop_only());
    f.display.fail_apply_at(
        Step::on(connector("DP-1"), ApplyStep::Configure),
        "bad match",
    );
    let mut blocker = RecordBlocker {
        inner: f.display.backend(),
        record: f.dir.path().join("state").join(JOURNAL_FILE),
    };
    let mut engine = Engine::new(
        f.dir.path().join("config"),
        f.dir.path().join("state"),
        Settings::default(),
        Box::new(f.clock.clone()),
    );
    let error = engine
        .apply(&mut blocker, &request(LayoutSource::Layout(extended())))
        .unwrap_err();
    let EngineError::Apply {
        error,
        recovery: None,
        record_problem: Some(RecordProblem::NotRemoved(_)),
    } = error
    else {
        panic!("expected the apply error with the record problem, got {error:?}");
    };
    assert!(matches!(error, ApplyError::StepFailed { .. }), "{error:?}");
    assert!(f.shows(&laptop_resolved()));
    assert!(f.profiles().is_empty());
}

#[test]
fn with_the_lid_closed_a_panel_left_lit_by_a_trial_does_not_hide_a_dark_external() {
    let lit_hdmi = ResolvedLayout {
        outputs: [(connector("HDMI-1"), settings(0, true))].into(),
    };

    // Revert: the layout before needs DP-1, which is gone; only the closed panel is on.
    let mut f = Fixture::new(two_externals_display());
    f.trial(LayoutSource::Layout(panel_only())).unwrap();
    f.display.disconnect(&connector("DP-1"));
    let (error, rescue) = rescue_of(f.engine.revert(&mut f.backend, CLOSED).unwrap_err());
    assert!(matches!(error, ApplyError::Rejected { .. }), "{error:?}");
    assert_eq!(rescue.map(|r| r.output), Some(connector("HDMI-1")));
    assert!(f.shows(&lit_hdmi));

    // Crash: the same, found at the next start.
    let mut f = Fixture::new(two_externals_display());
    f.trial(LayoutSource::Layout(panel_only())).unwrap();
    f.display.disconnect(&connector("DP-1"));
    f.restart();
    let report = f.engine.recover(&mut f.backend, CLOSED).unwrap();
    assert!(matches!(
        report.record,
        Some(RecordOutcome::Reapplied(Err(ApplyError::Rejected { .. })))
    ));
    assert_eq!(report.rescue.map(|r| r.output), Some(connector("HDMI-1")));
    assert!(f.shows(&lit_hdmi));
}

#[derive(Debug, Clone, Copy)]
enum Op {
    Apply,
    TrialApply,
    Revert,
}

struct CrashCase {
    name: &'static str,
    display: fn() -> FakeDisplay,
    op: Op,
    target: fn() -> Layout,
    lid: Option<LidReading>,
    /// A connector unplugged after the crash, before the next start.
    unplug: Option<&'static str>,
    /// Whether the record can be neither read nor removed at the next start.
    block_record: bool,
}

/// The steps the apply of `case` runs: of the target for an apply or a trial, of the
/// layout before the trial for a revert.
fn steps_of(case: &CrashCase) -> Vec<Step> {
    let mut f = Fixture::new((case.display)());
    let outputs = f.backend.query().unwrap();
    match case.op {
        Op::Apply | Op::TrialApply => {
            let (setup, _) = fingerprint(&outputs, OPEN, true).unwrap();
            let target = (case.target)().resolve(&setup.setup).unwrap();
            f.display.steps(&target)
        }
        Op::Revert => {
            let previous = recovery::current_layout(&outputs);
            f.trial(LayoutSource::Layout((case.target)())).unwrap();
            f.display.steps(&previous)
        }
    }
}

/// The process dies (the connection drops) at every step of every apply, trial and revert
/// below; the next start must leave an output lit that someone can see. The cases cover a
/// record that cannot be read at that start, and a panel behind a closed lid.
#[test]
fn a_crash_at_every_step_ends_with_a_lit_output() {
    let cases = [
        CrashCase {
            name: "apply that turns the only lit output off first",
            display: external_only_display,
            op: Op::Apply,
            target: panel_only,
            lid: OPEN,
            unplug: None,
            block_record: false,
        },
        CrashCase {
            name: "the same with a record that cannot be read",
            display: external_only_display,
            op: Op::Apply,
            target: panel_only,
            lid: OPEN,
            unplug: None,
            block_record: true,
        },
        CrashCase {
            name: "trial to the closed panel, its external unplugged",
            display: two_externals_display,
            op: Op::TrialApply,
            target: panel_only,
            lid: CLOSED,
            unplug: Some("DP-1"),
            block_record: false,
        },
        CrashCase {
            name: "the same with a record that cannot be read",
            display: two_externals_display,
            op: Op::TrialApply,
            target: panel_only,
            lid: CLOSED,
            unplug: Some("DP-1"),
            block_record: true,
        },
        CrashCase {
            name: "revert from the closed panel, the external unplugged",
            display: two_externals_display,
            op: Op::Revert,
            target: panel_only,
            lid: CLOSED,
            unplug: Some("DP-1"),
            block_record: false,
        },
        CrashCase {
            name: "apply on an open laptop",
            display: laptop_only,
            op: Op::Apply,
            target: extended,
            lid: OPEN,
            unplug: None,
            block_record: false,
        },
        CrashCase {
            name: "revert on an open laptop",
            display: laptop_only,
            op: Op::Revert,
            target: extended,
            lid: OPEN,
            unplug: None,
            block_record: false,
        },
    ];
    for case in &cases {
        let steps = steps_of(case);
        assert!(!steps.is_empty(), "{}: no steps", case.name);
        for step in steps {
            let at = format!("{} (crash at {step:?})", case.name);
            let mut f = Fixture::new((case.display)());
            let source = LayoutSource::Layout((case.target)());
            if let Op::Revert = case.op {
                f.trial(source.clone()).unwrap();
            }
            f.display.drop_connection_at(step);
            let error = match case.op {
                Op::Apply => f.apply(source).map(drop),
                Op::TrialApply => f.trial(source).map(drop),
                Op::Revert => f.engine.revert(&mut f.backend, case.lid).map(drop),
            }
            .unwrap_err();
            assert!(
                matches!(
                    error,
                    EngineError::Apply {
                        error: ApplyError::Backend(BackendError::ConnectionLost(_)),
                        ..
                    }
                ),
                "{at}: {error:?}"
            );
            if let Some(name) = case.unplug {
                f.display.disconnect(&connector(name));
            }
            f.restart();
            if case.block_record {
                block_record(&f);
            }
            let report = f
                .engine
                .recover(&mut f.backend, case.lid)
                .unwrap_or_else(|e| panic!("{at}: recovery failed: {e:?}"));
            assert!(
                lit_for_user(&f.backend.query().unwrap(), case.lid),
                "{at}: nothing lit after {report:?}"
            );
            if case.block_record {
                assert!(
                    matches!(report.record_problem, Some(RecordProblem::NotRead(_))),
                    "{at}: {report:?}"
                );
            } else {
                assert_eq!(report.record_problem, None, "{at}");
                assert!(!f.journal_exists(), "{at}: record left behind");
            }
        }
    }
}

// --- Hooks (R-DMN-4) ---------------------------------------------------------------------

mod hooks {
    use std::{
        io,
        sync::atomic::{AtomicBool, Ordering},
    };

    use super::*;
    use crate::hooks::{CommandSpec, Finish, HookExec, ProcessResult, ProcessRunner};

    /// What the world looked like when a hook ran.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Call {
        program: String,
        event: String,
        profile: String,
        fingerprint: String,
        /// How many layouts had been applied by then.
        applied: usize,
        /// Whether the gate's guard had been dropped.
        gate_released: bool,
    }

    #[derive(Clone)]
    struct Recorder {
        display: FakeDisplay,
        released: Arc<AtomicBool>,
        calls: Arc<Mutex<Vec<Call>>>,
        finish: Arc<Mutex<Finish>>,
        timeouts: Arc<Mutex<Vec<Duration>>>,
    }

    impl Recorder {
        fn new(display: &FakeDisplay) -> Self {
            Self {
                display: display.clone(),
                released: Arc::new(AtomicBool::new(false)),
                calls: Arc::default(),
                finish: Arc::new(Mutex::new(Finish::Exited(Some(0)))),
                timeouts: Arc::default(),
            }
        }

        fn always(&self, finish: Finish) {
            *self.finish.lock().unwrap() = finish;
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ProcessRunner for Recorder {
        fn run(&self, spec: &CommandSpec, timeout: Duration) -> io::Result<ProcessResult> {
            self.timeouts.lock().unwrap().push(timeout);
            self.calls.lock().unwrap().push(Call {
                program: spec.program.clone(),
                event: spec.env["CRABRANDR_HOOK"].clone(),
                profile: spec.env["CRABRANDR_PROFILE"].clone(),
                fingerprint: spec.env["CRABRANDR_FINGERPRINT"].clone(),
                applied: self.display.applied().len(),
                gate_released: self.released.load(Ordering::SeqCst),
            });
            Ok(ProcessResult {
                finish: *self.finish.lock().unwrap(),
                stdout: Vec::new(),
                stderr: Vec::new(),
                truncated: false,
            })
        }
    }

    fn hooks(pre: &[&str], post: &[&str]) -> Hooks {
        Hooks {
            pre_apply: pre.iter().map(|s| s.to_string()).collect(),
            post_apply: post.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn fixture(global: Hooks) -> (Fixture, Recorder) {
        let mut f = Fixture::new(laptop_only());
        let recorder = Recorder::new(&f.display);
        let exec = HookExec::new(global, Duration::from_secs(10), Box::new(recorder.clone()));
        f.engine = Engine::new(
            f.dir.path().join("config"),
            f.dir.path().join("state"),
            Settings::default(),
            Box::new(f.clock.clone()),
        )
        .with_hooks(exec);
        (f, recorder)
    }

    fn save_desk(f: &Fixture, hooks: Hooks) {
        f.store()
            .profiles()
            .create(Profile {
                name: "desk".into(),
                fingerprint: f.fingerprint(),
                layout: extended(),
                hooks,
            })
            .unwrap();
    }

    #[test]
    fn a_configured_hook_timeout_of_zero_reaches_the_runner_as_at_least_one_second() {
        let mut f = Fixture::new(laptop_only());
        let recorder = Recorder::new(&f.display);
        let config = crabrandr_core::config::HooksConfig {
            pre_apply: vec!["pre".into()],
            post_apply: Vec::new(),
            hook_timeout_s: 0,
        };
        f.engine = Engine::configured(
            f.dir.path().join("config"),
            f.dir.path().join("state"),
            Settings::default(),
            Box::new(f.clock.clone()),
            &config,
            Box::new(recorder.clone()),
        );

        f.apply(LayoutSource::Layout(extended())).unwrap();

        assert_eq!(
            *recorder.timeouts.lock().unwrap(),
            [crate::hooks::MIN_HOOK_TIMEOUT]
        );
    }

    #[test]
    fn global_and_profile_hooks_run_around_the_apply_with_the_profile_in_the_environment() {
        let (mut f, recorder) = fixture(hooks(&["g-pre"], &["g-post"]));
        save_desk(&f, hooks(&["p-pre"], &["p-post"]));
        let fingerprint = f.fingerprint().to_string();

        f.apply(LayoutSource::Profile("desk".into())).unwrap();

        let calls = recorder.calls();
        let seen: Vec<_> = calls
            .iter()
            .map(|c| (c.program.as_str(), c.event.as_str(), c.applied))
            .collect();
        assert_eq!(
            seen,
            [
                ("g-pre", "pre_apply", 0),
                ("p-pre", "pre_apply", 0),
                ("g-post", "post_apply", 1),
                ("p-post", "post_apply", 1),
            ]
        );
        assert!(
            calls
                .iter()
                .all(|c| c.profile == "desk" && c.fingerprint == fingerprint)
        );
    }

    #[test]
    fn a_layout_that_is_no_profile_runs_only_the_global_hooks_with_an_empty_name() {
        let (mut f, recorder) = fixture(hooks(&["g-pre"], &[]));
        f.apply(LayoutSource::Layout(extended())).unwrap();
        let calls = recorder.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].profile, "");
    }

    #[test]
    fn failing_and_hanging_hooks_never_block_or_undo_the_apply() {
        for finish in [
            Finish::Exited(Some(1)),
            Finish::Exited(None),
            Finish::TimedOut,
        ] {
            let (mut f, recorder) = fixture(hooks(&["pre"], &["post"]));
            recorder.always(finish);

            let applied = f.apply(LayoutSource::Layout(extended())).unwrap();

            assert_eq!(applied.saved, SaveResult::Created("laptop+del-0000".into()));
            assert!(f.shows(&extended_resolved()), "{finish:?}");
            assert_eq!(recorder.calls().len(), 2, "{finish:?}");
        }
    }

    #[test]
    fn a_hook_that_cannot_start_does_not_block_the_apply() {
        struct Missing;
        impl ProcessRunner for Missing {
            fn run(&self, _: &CommandSpec, _: Duration) -> io::Result<ProcessResult> {
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
        }
        let mut f = Fixture::new(laptop_only());
        f.engine = Engine::new(
            f.dir.path().join("config"),
            f.dir.path().join("state"),
            Settings::default(),
            Box::new(f.clock.clone()),
        )
        .with_hooks(HookExec::new(
            hooks(&["a"], &["b"]),
            Duration::from_secs(1),
            Box::new(Missing),
        ));
        f.apply(LayoutSource::Layout(extended())).unwrap();
        assert!(f.shows(&extended_resolved()));
    }

    #[test]
    fn no_post_hook_runs_when_the_apply_fails() {
        let (mut f, recorder) = fixture(hooks(&["pre"], &["post"]));
        f.display.fail_apply_at(
            Step::on(connector("DP-1"), ApplyStep::Configure),
            "no signal",
        );
        assert!(f.apply(LayoutSource::Layout(extended())).is_err());
        let events: Vec<_> = recorder.calls().into_iter().map(|c| c.event).collect();
        assert_eq!(events, ["pre_apply"]);
        assert!(f.shows(&laptop_resolved()));
    }

    #[test]
    fn post_hooks_run_when_the_layout_is_on_screen_but_not_saved() {
        let (mut f, recorder) = fixture(hooks(&[], &["post"]));
        // A file where the profile directory should be makes the save fail.
        fs::create_dir_all(f.dir.path().join("config")).unwrap();
        fs::write(f.dir.path().join("config/profiles"), "not a directory").unwrap();

        let result = f.apply(LayoutSource::Layout(extended()));

        assert!(matches!(result, Err(EngineError::Save(_))), "{result:?}");
        assert!(f.shows(&extended_resolved()));
        assert_eq!(recorder.calls().len(), 1);
    }

    #[test]
    fn a_trial_runs_pre_hooks_before_and_post_hooks_after_it_starts_and_none_at_the_end() {
        let (mut f, recorder) = fixture(hooks(&["pre"], &["post"]));
        f.trial(LayoutSource::Layout(extended())).unwrap();
        let seen: Vec<_> = recorder
            .calls()
            .iter()
            .map(|c| (c.event.clone(), c.applied))
            .collect();
        assert_eq!(
            seen,
            [("pre_apply".to_string(), 0), ("post_apply".to_string(), 1)]
        );

        f.engine.revert(&mut f.backend, OPEN).unwrap();
        assert_eq!(recorder.calls().len(), 2);
    }

    #[test]
    fn a_pre_hook_that_changes_the_screen_is_taken_into_account() {
        // The hook switches the external monitor on; the layout before the apply, which a
        // rollback returns to, must include that.
        #[derive(Clone)]
        struct Changes(FakeDisplay);
        impl ProcessRunner for Changes {
            fn run(&self, _: &CommandSpec, _: Duration) -> io::Result<ProcessResult> {
                self.0
                    .connect(output("DP-1", Some(edid(1)), settings(1920, false)));
                Ok(ProcessResult {
                    finish: Finish::Exited(Some(0)),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    truncated: false,
                })
            }
        }
        let mut f = Fixture::new(laptop_only());
        f.engine = Engine::new(
            f.dir.path().join("config"),
            f.dir.path().join("state"),
            Settings::default(),
            Box::new(f.clock.clone()),
        )
        .with_hooks(HookExec::new(
            hooks(&["switch-on"], &[]),
            Duration::from_secs(1),
            Box::new(Changes(f.display.clone())),
        ));
        f.display
            .fail_apply_at(Step::on(connector("DP-1"), ApplyStep::Primary), "refused");

        assert!(f.apply(LayoutSource::Layout(extended())).is_err());

        let before_apply = ResolvedLayout {
            outputs: [
                (connector("eDP-1"), settings(0, true)),
                (connector("DP-1"), settings(1920, false)),
            ]
            .into(),
        };
        assert!(
            f.shows(&before_apply),
            "rolled back to the layout the hook made"
        );
    }

    /// Drops with a flag the recorder can read, as the pause permit does.
    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn the_gate_is_held_over_the_apply_and_released_before_the_post_hooks() {
        let (mut f, recorder) = fixture(hooks(&["pre"], &["post"]));
        let released = recorder.released.clone();
        let gate_called_at = Arc::new(Mutex::new(None));
        let probe = (recorder.clone(), gate_called_at.clone());

        f.engine
            .apply_gated(
                &mut f.backend,
                &request(LayoutSource::Layout(extended())),
                || {
                    // Called after the pre hook and before the layout.
                    *probe.1.lock().unwrap() =
                        Some((probe.0.calls().len(), probe.0.display.applied().len()));
                    Some(Guard(released))
                },
            )
            .unwrap();

        assert_eq!(*gate_called_at.lock().unwrap(), Some((1, 0)));
        let calls = recorder.calls();
        assert!(!calls[0].gate_released, "pre hook ran before the gate");
        assert!(
            calls[1].gate_released,
            "post hook ran with the gate still held"
        );
    }

    #[test]
    fn a_closed_gate_applies_nothing_and_runs_no_post_hook() {
        let (mut f, recorder) = fixture(hooks(&[], &["post"]));
        let result = f.engine.apply_gated(
            &mut f.backend,
            &request(LayoutSource::Layout(extended())),
            || None::<()>,
        );
        assert!(matches!(result, Err(EngineError::NotStarted)), "{result:?}");
        assert!(f.display.applied().is_empty());
        assert!(recorder.calls().is_empty());
        assert!(!f.journal_exists());
    }
}

// --- save_current ------------------------------------------------------------------------

impl Fixture {
    fn save_current(&self, name: Option<&str>) -> Result<SavedCurrent, SaveCurrentError> {
        self.engine
            .save_current(&self.backend.query().unwrap(), OPEN, name)
    }

    fn create_profile(&self, name: &str, fingerprint: Fingerprint, layout: Layout) {
        self.store()
            .profiles()
            .create(Profile {
                name: name.to_owned(),
                fingerprint,
                layout,
                hooks: Hooks::default(),
            })
            .unwrap();
    }
}

fn on_screen_layout() -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, settings(0, true)),
            (monitor(1), OutputConfig::Disabled),
        ]
        .into(),
    }
}

#[test]
fn save_current_as_adds_a_profile_beside_the_setups_and_chooses_it_once() {
    let f = Fixture::new(laptop_only());
    f.create_profile("desk", f.fingerprint(), panel_only());
    let desk = std::fs::read(f.dir.path().join("config/profiles/desk.toml")).unwrap();
    let saved = f
        .engine
        .save_current_as(&f.backend.query().unwrap(), OPEN, "home", false)
        .unwrap();
    assert_eq!(
        (saved.result, saved.profile.as_str(), saved.renamed_from),
        (SaveKind::Created, "home", None)
    );
    let mut names: Vec<_> = f.profiles().into_iter().map(|p| p.name).collect();
    names.sort();
    assert_eq!(names, ["desk", "home"]);
    assert_eq!(
        std::fs::read(f.dir.path().join("config/profiles/desk.toml")).unwrap(),
        desk,
        "the other profile is left as it was"
    );
    assert_eq!(
        f.engine.profile_for(&f.fingerprint()).as_deref(),
        Some("home")
    );
    assert_eq!(f.store().times_chosen(&f.fingerprint()), Some(1));
    assert!(f.display.applied().is_empty());
}

#[test]
fn save_current_as_replaces_only_a_profile_of_the_setup_named_and_agreed_to() {
    let f = Fixture::new(laptop_only());
    f.create_profile("desk", f.fingerprint(), panel_only());
    f.create_profile("other", Fingerprint::new("another setup"), panel_only());
    let outputs = f.backend.query().unwrap();
    for (name, replace) in [("desk", false), ("other", false), ("other", true)] {
        let error = f
            .engine
            .save_current_as(&outputs, OPEN, name, replace)
            .unwrap_err();
        assert!(
            matches!(&error, SaveCurrentError::NameTaken(taken) if taken == name),
            "{error:?}"
        );
    }
    assert_eq!(
        f.profiles()
            .iter()
            .filter(|p| p.layout == panel_only())
            .count(),
        2
    );

    let saved = f
        .engine
        .save_current_as(&outputs, OPEN, "desk", true)
        .unwrap();
    assert_eq!(saved.result, SaveKind::Replaced);
    let layout = |name: &str| {
        f.profiles()
            .into_iter()
            .find(|p| p.name == name)
            .unwrap()
            .layout
    };
    assert_eq!(layout("desk"), on_screen_layout());
    assert_eq!(layout("other"), panel_only());
}

#[test]
fn save_current_creates_a_profile_named_after_the_monitors() {
    let f = Fixture::new(laptop_only());
    let saved = f.save_current(None).unwrap();
    assert_eq!(saved.result, SaveKind::Created);
    assert_eq!(saved.profile, "laptop+del-0000");
    assert_eq!(saved.renamed_from, None);
    assert_eq!(saved.fingerprint, f.fingerprint());
    let profiles = f.profiles();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].layout, on_screen_layout());
    assert!(f.display.applied().is_empty(), "nothing is applied");
    // A second profile for another setup never takes the generated name.
    let again = f.save_current(None).unwrap();
    assert_eq!(
        (again.result, again.profile.as_str()),
        (SaveKind::Unchanged, "laptop+del-0000")
    );
}

#[test]
fn save_current_with_a_name_creates_that_profile() {
    let f = Fixture::new(laptop_only());
    let saved = f.save_current(Some("office")).unwrap();
    assert_eq!(
        (saved.result, saved.profile.as_str()),
        (SaveKind::Created, "office")
    );
    assert_eq!(f.profiles()[0].name, "office");
}

#[test]
fn save_current_replaces_the_layout_of_the_profile_for_the_setup_and_keeps_its_name() {
    let f = Fixture::new(laptop_only());
    f.create_profile("mine", f.fingerprint(), panel_only());
    let saved = f.save_current(None).unwrap();
    assert_eq!(
        (saved.result, saved.profile.as_str()),
        (SaveKind::Replaced, "mine")
    );
    let profiles = f.profiles();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].layout, on_screen_layout());
    assert_eq!(f.save_current(None).unwrap().result, SaveKind::Unchanged);
}

#[test]
fn save_current_with_a_name_renames_the_profile_of_the_setup() {
    let f = Fixture::new(laptop_only());
    f.create_profile("mine", f.fingerprint(), panel_only());
    let saved = f.save_current(Some("work")).unwrap();
    assert_eq!(
        (
            saved.result,
            saved.profile.as_str(),
            saved.renamed_from.as_deref()
        ),
        (SaveKind::Replaced, "work", Some("mine"))
    );
    let profiles = f.profiles();
    assert_eq!(profiles.len(), 1);
    assert_eq!(
        (profiles[0].name.as_str(), &profiles[0].layout),
        ("work", &on_screen_layout())
    );
    // The same layout again, under yet another name: only the rename.
    let saved = f.save_current(Some("home")).unwrap();
    assert_eq!(
        (saved.result, saved.renamed_from.as_deref()),
        (SaveKind::Unchanged, Some("work"))
    );
    assert_eq!(f.profiles()[0].name, "home");
}

#[test]
fn a_taken_name_is_not_said_to_belong_to_another_setup() {
    // A save that lands on another profile of the same setup is refused with it too.
    let message = SaveCurrentError::NameTaken("work".to_owned()).to_string();
    assert!(message.contains("`work` exists already"), "{message}");
    assert!(!message.contains("another setup"), "{message}");
}

#[test]
fn save_current_does_not_take_over_a_profile_of_another_setup() {
    let f = Fixture::new(laptop_only());
    let other = Fingerprint::new("7".repeat(64));
    f.create_profile("other", other.clone(), panel_only());
    for existing in [false, true] {
        if existing {
            f.save_current(Some("office")).unwrap();
        }
        let error = f.save_current(Some("other")).unwrap_err();
        assert!(matches!(error, SaveCurrentError::NameTaken(_)), "{error}");
    }
    let stored = f.store().profiles().load("other").unwrap().value;
    assert_eq!((stored.fingerprint, stored.layout), (other, panel_only()));
    assert!(f.profiles().iter().any(|p| p.name == "office"));
}

#[test]
fn save_current_refuses_a_screen_with_nothing_on() {
    let f = Fixture::new(FakeDisplay::new([output(
        "DP-1",
        Some(edid(1)),
        OutputConfig::Disabled,
    )]));
    let error = f.save_current(None).unwrap_err();
    assert!(matches!(error, SaveCurrentError::NothingOn), "{error}");
    assert!(f.profiles().is_empty());
}

#[test]
fn save_current_refuses_while_a_record_of_an_apply_is_in_place() {
    let f = Fixture::new(laptop_only());
    leave_record(&f, RecordKind::Apply);
    let error = f.save_current(None).unwrap_err();
    assert!(matches!(error, SaveCurrentError::ApplyRecord), "{error}");
    assert!(error.to_string().contains("crabrandr apply"), "{error}");
    assert!(f.profiles().is_empty());
    // A record that cannot be read counts: something was under way.
    fs::write(f.dir.path().join("state").join(JOURNAL_FILE), "garbage").unwrap();
    assert!(matches!(
        f.save_current(None).unwrap_err(),
        SaveCurrentError::ApplyRecord
    ));
    f.engine.journal.remove().unwrap();
    f.save_current(None).unwrap();
}

#[test]
fn save_current_refuses_while_a_profile_file_cannot_be_read() {
    let f = Fixture::new(laptop_only());
    let dir = f.dir.path().join("config").join("profiles");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("broken.toml"), "this is not a profile").unwrap();
    let error = f.save_current(None).unwrap_err();
    assert!(matches!(error, SaveCurrentError::Unreadable(_)), "{error}");
    assert!(error.to_string().contains("broken.toml"), "{error}");
    assert_eq!(
        fs::read_dir(&dir).unwrap().count(),
        1,
        "no duplicate was made"
    );
}

#[test]
fn a_failed_rename_puts_the_old_layout_back() {
    let f = Fixture::new(laptop_only());
    f.create_profile("mine", f.fingerprint(), panel_only());
    let before = fs::read_to_string(f.dir.path().join("config/profiles/mine.toml")).unwrap();
    let outputs = f.backend.query().unwrap();
    let error = f
        .engine
        .save_current_with(
            &outputs,
            OPEN,
            Some("work"),
            |profiles, stored| profiles.save(stored),
            |_, _, _| Err(StoreError::Changed("mine".into())),
        )
        .unwrap_err();
    assert!(
        matches!(
            &error,
            SaveCurrentError::RenameFailed {
                restore_failed: None,
                ..
            }
        ),
        "{error}"
    );
    assert!(error.to_string().contains("nothing was changed"), "{error}");
    let after = fs::read_to_string(f.dir.path().join("config/profiles/mine.toml")).unwrap();
    assert_eq!(after, before, "the profile is as it was");
    assert_eq!(f.profiles().len(), 1);
}

#[test]
fn a_failed_rename_that_cannot_be_undone_says_what_state_it_left() {
    let f = Fixture::new(laptop_only());
    f.create_profile("mine", f.fingerprint(), panel_only());
    let outputs = f.backend.query().unwrap();
    let error = f
        .engine
        .save_current_with(
            &outputs,
            OPEN,
            Some("work"),
            |profiles, stored| profiles.save(stored),
            |profiles, from, _| {
                profiles.delete(from).unwrap();
                Err(StoreError::Changed(from.to_owned()))
            },
        )
        .unwrap_err();
    assert!(
        matches!(
            &error,
            SaveCurrentError::RenameFailed {
                restore_failed: Some(_),
                ..
            }
        ),
        "{error}"
    );
    assert!(error.to_string().contains("already written"), "{error}");
}

#[test]
fn a_layout_write_that_fails_renames_nothing() {
    let f = Fixture::new(laptop_only());
    f.create_profile("mine", f.fingerprint(), panel_only());
    let outputs = f.backend.query().unwrap();
    let result = f.engine.save_current_with(
        &outputs,
        OPEN,
        Some("work"),
        |_, _| Err(StoreError::Changed("mine".into())),
        |_, _, _| panic!("the rename must not run when the layout could not be written"),
    );
    assert!(
        matches!(result, Err(SaveCurrentError::Store(_))),
        "{result:?}"
    );
    let profiles = f.profiles();
    assert_eq!(
        (profiles[0].name.as_str(), &profiles[0].layout),
        ("mine", &panel_only())
    );
}

// --- Leftovers from the engine review, fixed with M2-04 ---------------------------------

#[test]
fn a_revert_whose_record_cannot_be_removed_is_still_a_revert_with_a_warning() {
    let mut f = Fixture::new(laptop_only());
    f.trial(LayoutSource::Layout(extended())).unwrap();
    block_record(&f);
    let end = f.engine.revert(&mut f.backend, OPEN).unwrap();
    assert!(
        matches!(
            end,
            TrialEnd::Reverted {
                reason: RevertReason::Requested,
                record_problem: Some(RecordProblem::NotRemoved(_)),
            }
        ),
        "{end:?}"
    );
    assert!(f.shows(&laptop_resolved()));
    assert_eq!(f.engine.trial_deadline(), None);
    assert!(f.profiles().is_empty());
}

#[test]
fn an_expired_trial_whose_record_cannot_be_removed_is_reverted_with_a_warning() {
    let mut f = Fixture::new(laptop_only());
    f.trial(LayoutSource::Layout(extended())).unwrap();
    block_record(&f);
    f.clock.advance(15);
    let end = f.engine.poll(&mut f.backend, OPEN).unwrap();
    assert!(
        matches!(
            end,
            Some(TrialEnd::Reverted {
                reason: RevertReason::Expired,
                record_problem: Some(RecordProblem::NotRemoved(_)),
            })
        ),
        "{end:?}"
    );
    assert!(f.shows(&laptop_resolved()));
}

/// A backend whose queries start failing once a given number more have succeeded.
struct FlakyQueries {
    inner: FakeBackend,
    left: Arc<std::sync::atomic::AtomicUsize>,
}

impl FlakyQueries {
    fn new(inner: FakeBackend) -> Self {
        Self {
            inner,
            left: Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX)),
        }
    }

    /// From now on, `n` more queries succeed; the ones after fail.
    fn fail_after(&self, n: usize) {
        self.left.store(n, std::sync::atomic::Ordering::SeqCst);
    }
}

impl DisplayBackend for FlakyQueries {
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        use std::sync::atomic::Ordering::SeqCst;
        if self
            .left
            .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
            .is_err()
        {
            return Err(BackendError::Request("query refused by the test".into()));
        }
        self.inner.query()
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.inner.apply(layout)
    }

    fn subscribe(&self) -> Result<crabrandr_core::backend::EventReceiver, BackendError> {
        self.inner.subscribe()
    }
}

#[test]
fn a_failing_query_for_the_rescue_keeps_the_record_problem() {
    let mut f = Fixture::new(laptop_only());
    let mut backend = FlakyQueries::new(f.display.backend());
    leave_record(&f, RecordKind::Apply);
    block_record(&f);
    // The first query of the recovery succeeds, the one of the rescue fails.
    backend.fail_after(1);
    let error = f.engine.recover(&mut backend, OPEN).unwrap_err();
    let EngineError::RescueQuery {
        error: BackendError::Request(_),
        settled,
    } = error
    else {
        panic!("expected a failed query for the rescue, got {error:?}");
    };
    assert!(
        matches!(
            *settled,
            RecoveryReport {
                record: None,
                rescue: None,
                record_problem: Some(RecordProblem::NotRead(_)),
            }
        ),
        "{settled:?}"
    );
}

#[test]
fn a_failed_rollback_in_a_revert_keeps_the_record_problem_when_the_rescue_cannot_query() {
    let mut f = Fixture::new(laptop_only());
    let mut backend = FlakyQueries::new(f.display.backend());
    f.engine
        .trial_apply(&mut backend, &request(LayoutSource::Layout(extended())))
        .unwrap();
    f.display.fail_apply_at(
        Step::on(connector("eDP-1"), ApplyStep::Primary),
        "bad match",
    );
    f.display.fail_rollback("gone wrong");
    block_record(&f);
    // The failed rollback starts a recovery: its first query succeeds, the rescue's fails.
    backend.fail_after(1);
    let error = f.engine.revert(&mut backend, OPEN).unwrap_err();
    let EngineError::Apply {
        error: ApplyError::RollbackFailed { .. },
        recovery: Some(recovery),
        ..
    } = error
    else {
        panic!("expected a failed rollback with recovery, got {error:?}");
    };
    assert!(
        matches!(
            *recovery,
            Err(EngineError::RescueQuery { ref settled, .. })
                if matches!(settled.record_problem, Some(RecordProblem::NotRead(_)))
        ),
        "{recovery:?}"
    );
    assert_eq!(f.engine.trial_deadline(), None);
}

#[test]
fn a_trial_can_have_its_own_timeout() {
    let mut f = Fixture::new(laptop_only());
    let started = f
        .engine
        .trial_apply_for(
            &mut f.backend,
            &request(LayoutSource::Layout(extended())),
            Duration::from_secs(40),
        )
        .unwrap();
    assert_eq!(started.deadline, f.clock.now() + Duration::from_secs(40));
    f.engine.revert(&mut f.backend, OPEN).unwrap();
    let started = f
        .engine
        .trial_apply_for(
            &mut f.backend,
            &request(LayoutSource::Layout(extended())),
            Duration::ZERO,
        )
        .unwrap();
    assert_eq!(started.deadline, f.clock.now() + MIN_CONFIRM_TIMEOUT);
}

// --- The daemon's own apply of the profile that matches (R-DMN-1, R-DMN-3) ---------------

mod matching {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    use super::*;
    use crate::hooks::{CommandSpec, Finish, ProcessResult};

    /// Records the hooks run; the `pre_apply` hook unplugs `DP-1` when `unplug` is set.
    #[derive(Clone)]
    struct Runner {
        display: FakeDisplay,
        unplug: bool,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl ProcessRunner for Runner {
        fn run(&self, spec: &CommandSpec, _timeout: Duration) -> std::io::Result<ProcessResult> {
            let event = spec.env["CRABRANDR_HOOK"].clone();
            if self.unplug && event == "pre_apply" {
                self.display.disconnect(&connector("DP-1"));
            }
            self.calls.lock().unwrap().push(event);
            Ok(ProcessResult {
                finish: Finish::Exited(Some(0)),
                stdout: Vec::new(),
                stderr: Vec::new(),
                truncated: false,
            })
        }
    }

    /// An engine with a `pre` and a `post` hook on [`laptop_only`], and the profile `desk`
    /// ([`extended`]) for its setup.
    fn fixture(unplug: bool) -> (Fixture, Runner) {
        let mut f = Fixture::new(laptop_only());
        let runner = Runner {
            display: f.display.clone(),
            unplug,
            calls: Arc::default(),
        };
        let hooks = Hooks {
            pre_apply: vec!["pre".into()],
            post_apply: vec!["post".into()],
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
            Box::new(runner.clone()),
        ));
        f.create_profile("desk", f.fingerprint(), extended());
        (f, runner)
    }

    impl Fixture {
        fn apply_matching(&mut self, unchanged_from: Option<&Fingerprint>) -> MatchAttempt {
            self.engine.apply_matching_gated(
                &mut self.backend,
                OPEN,
                unchanged_from.map_or(&[], std::slice::from_ref),
                None,
                || false,
                || Some(()),
            )
        }
    }

    #[test]
    fn the_profile_of_the_setup_is_applied_and_not_saved_again() {
        let (mut f, runner) = fixture(false);
        let before = f.profiles();
        let attempt = f.apply_matching(None);
        let Ok(Matched::Applied { profile, applied }) = attempt.result else {
            panic!("{attempt:?}");
        };
        assert_eq!(profile.as_deref(), Some("desk"));
        assert_eq!(applied.saved, SaveResult::Off);
        assert_eq!(
            attempt.setup,
            Some(SeenSetup {
                fingerprint: f.fingerprint(),
                connectors: vec![connector("DP-1"), connector("eDP-1")],
                profile: Some("desk".to_owned()),
            })
        );
        assert!(attempt.started);
        assert!(f.shows(&extended_resolved()));
        assert_eq!(f.profiles(), before);
        assert_eq!(*runner.calls.lock().unwrap(), ["pre_apply", "post_apply"]);
    }

    #[test]
    fn nothing_happens_when_the_layout_of_the_profile_is_shown() {
        let (mut f, runner) = fixture(false);
        f.display.backend().apply(&extended_resolved()).unwrap();
        let applied_before = f.display.applied().len();
        let attempt = f.apply_matching(None);
        assert!(
            matches!(&attempt.result, Ok(Matched::AlreadyShown { profile }) if profile == "desk"),
            "{attempt:?}"
        );
        assert_eq!(f.display.applied().len(), applied_before);
        assert!(runner.calls.lock().unwrap().is_empty(), "no hook runs");
        assert!(!f.journal_exists());
    }

    #[test]
    fn nothing_happens_for_a_setup_without_a_profile() {
        let (mut f, runner) = fixture(false);
        f.display.disconnect(&connector("DP-1"));
        let attempt = f.apply_matching(None);
        assert!(
            matches!(&attempt.result, Ok(Matched::Unknown { unreadable, .. }) if unreadable.is_empty()),
            "{attempt:?}"
        );
        assert_eq!(attempt.fingerprint(), Some(&f.fingerprint()));
        assert_eq!(attempt.setup.unwrap().profile, None);
        assert!(f.display.applied().is_empty());
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn nothing_happens_when_the_setup_is_the_one_seen_last() {
        let (mut f, runner) = fixture(false);
        let seen = f.fingerprint();
        let attempt = f.apply_matching(Some(&seen));
        assert!(
            matches!(attempt.result, Ok(Matched::SameSetup)),
            "{attempt:?}"
        );
        assert_eq!(attempt.fingerprint(), Some(&seen));
        // The profile is told even so: a client may have saved one since.
        assert_eq!(attempt.setup.unwrap().profile.as_deref(), Some("desk"));
        assert!(f.display.applied().is_empty());
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_profile_is_not_applied_once_the_hooks_saw_its_setup_change() {
        let (mut f, runner) = fixture(true);
        let before = f.fingerprint();
        let attempt = f.apply_matching(None);
        assert!(
            matches!(&attempt.result, Ok(Matched::SetupChanged { profile }) if profile == "desk"),
            "{attempt:?}"
        );
        // The setup it tells is the one before the change, so the caller sees a change
        // when it looks again, however the display reported it.
        assert_eq!(attempt.fingerprint(), Some(&before));
        assert_ne!(f.fingerprint(), before);
        assert!(!attempt.started);
        assert!(f.display.applied().is_empty());
        assert_eq!(*runner.calls.lock().unwrap(), ["pre_apply"]);
        assert!(!f.journal_exists());
    }

    #[test]
    fn a_closed_gate_applies_nothing_and_still_tells_the_setup() {
        let (mut f, _) = fixture(false);
        let attempt =
            f.engine
                .apply_matching_gated(&mut f.backend, OPEN, &[], None, || false, || None::<()>);
        assert!(
            matches!(attempt.result, Err(EngineError::NotStarted)),
            "{attempt:?}"
        );
        assert_eq!(attempt.fingerprint(), Some(&f.fingerprint()));
        assert!(!attempt.started);
        assert!(f.display.applied().is_empty());
    }

    #[test]
    fn while_held_back_no_hook_runs_and_nothing_is_applied() {
        let (mut f, runner) = fixture(false);
        let gate_asked = AtomicBool::new(false);
        let attempt = f.engine.apply_matching_gated(
            &mut f.backend,
            OPEN,
            &[],
            None,
            || true,
            || {
                gate_asked.store(true, SeqCst);
                Some(())
            },
        );
        assert!(
            matches!(attempt.result, Err(EngineError::NotStarted)),
            "{attempt:?}"
        );
        assert_eq!(attempt.fingerprint(), Some(&f.fingerprint()));
        assert!(!attempt.started);
        assert!(!gate_asked.load(SeqCst));
        assert!(runner.calls.lock().unwrap().is_empty(), "no hook runs");
        assert!(f.display.applied().is_empty());
    }

    #[test]
    fn held_back_is_not_asked_when_nothing_is_to_be_applied() {
        let (mut f, _) = fixture(false);
        f.display.backend().apply(&extended_resolved()).unwrap();
        let attempt = f.engine.apply_matching_gated(
            &mut f.backend,
            OPEN,
            &[],
            None,
            || panic!("asked"),
            || Some(()),
        );
        assert!(
            matches!(attempt.result, Ok(Matched::AlreadyShown { .. })),
            "{attempt:?}"
        );
    }

    #[test]
    fn a_failed_apply_counts_as_started() {
        let (mut f, _) = fixture(false);
        f.display
            .fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
        let attempt = f.apply_matching(None);
        assert!(
            matches!(attempt.result, Err(EngineError::Apply { .. })),
            "{attempt:?}"
        );
        assert!(attempt.started);
    }

    #[test]
    fn a_running_trial_refuses_it() {
        let (mut f, _) = fixture(false);
        f.trial(LayoutSource::Layout(extended())).unwrap();
        let attempt = f.apply_matching(None);
        assert!(
            matches!(attempt.result, Err(EngineError::TrialInProgress)),
            "{attempt:?}"
        );
    }
}

mod expect;
mod migrate;

mod panel_mode;

// --- The chosen profile of a setup (R-PROF-9) --------------------------------------------

mod choice {
    use super::*;

    /// `desk` ([`extended`]) and `work` (the same, the panel alone) for the setup on
    /// screen.
    fn two() -> Fixture {
        let f = Fixture::new(laptop_only());
        f.create_profile("desk", f.fingerprint(), extended());
        f.create_profile("work", f.fingerprint(), other());
        f
    }

    fn other() -> Layout {
        let mut layout = extended();
        for config in layout.outputs.values_mut().skip(1) {
            *config = OutputConfig::Disabled;
        }
        layout
    }

    fn apply(f: &mut Fixture, source: LayoutSource, save: bool) -> Applied {
        let request = ApplyRequest {
            save,
            ..request(source)
        };
        f.engine.apply(&mut f.backend, &request).unwrap()
    }

    fn by_name(name: &str) -> LayoutSource {
        LayoutSource::Profile(name.to_owned())
    }

    fn chosen(f: &Fixture) -> Option<String> {
        f.engine.profile_for(&f.fingerprint())
    }

    fn layout_of(f: &Fixture, name: &str) -> Layout {
        let found = f.profiles().into_iter().find(|p| p.name == name);
        found.unwrap().layout
    }

    #[test]
    fn a_profile_applied_by_name_becomes_the_setups_profile() {
        let mut f = two();
        assert_eq!(chosen(&f).as_deref(), Some("desk"));
        let before = f.profiles();
        let applied = apply(&mut f, by_name("work"), true);
        assert_eq!(applied.saved, SaveResult::Unchanged("work".to_owned()));
        assert!(applied.problems.is_empty());
        assert_eq!(chosen(&f).as_deref(), Some("work"));
        assert_eq!(f.profiles(), before);
    }

    #[test]
    fn auto_save_off_remembers_a_choice_and_no_save_does_not() {
        let mut f = two();
        apply(&mut f, by_name("work"), false);
        assert_eq!(chosen(&f).as_deref(), Some("desk"));
        f.engine.settings.auto_save = false;
        assert_eq!(apply(&mut f, by_name("work"), true).saved, SaveResult::Off);
        assert_eq!(chosen(&f).as_deref(), Some("work"));
    }

    #[test]
    fn a_layout_of_no_profile_replaces_the_chosen_one() {
        let mut f = two();
        apply(&mut f, by_name("work"), true);
        let applied = apply(&mut f, LayoutSource::Layout(extended()), true);
        assert_eq!(applied.saved, SaveResult::Replaced("work".to_owned()));
        assert_eq!(layout_of(&f, "work"), extended());
        assert_eq!(layout_of(&f, "desk"), extended());
        assert_eq!(chosen(&f).as_deref(), Some("work"));
    }

    #[test]
    fn a_confirmed_trial_chooses_and_a_reverted_one_does_not() {
        let mut f = two();
        let trial = request(by_name("work"));
        f.engine.trial_apply(&mut f.backend, &trial).unwrap();
        f.engine.revert(&mut f.backend, OPEN).unwrap();
        assert_eq!(chosen(&f).as_deref(), Some("desk"));
        f.engine.trial_apply(&mut f.backend, &trial).unwrap();
        f.engine.confirm(&mut f.backend, OPEN).unwrap();
        assert_eq!(chosen(&f).as_deref(), Some("work"));
    }

    #[test]
    fn save_writes_the_chosen_profile_and_a_rename_keeps_it_chosen() {
        let mut f = two();
        apply(&mut f, by_name("work"), true);
        f.display.backend().apply(&extended_resolved()).unwrap();
        let outputs = f.backend.query().unwrap();

        let saved = f.engine.save_current(&outputs, OPEN, Some("zulu")).unwrap();

        assert_eq!(saved.renamed_from.as_deref(), Some("work"));
        assert_eq!(chosen(&f).as_deref(), Some("zulu"));
    }

    #[test]
    fn a_choice_that_cannot_be_written_is_a_warning_not_a_failed_apply() {
        let mut f = two();
        std::fs::write(f.dir.path().join("config/preferred.toml"), "[").unwrap();
        let applied = apply(&mut f, by_name("work"), true);
        assert!(
            matches!(applied.problems[..], [RecordProblem::NotRemembered(_)]),
            "{:?}",
            applied.problems
        );
    }

    /// Makes the choice of `work` impossible to follow: by hand, the file of choices is
    /// broken or the profile is renamed. Returns the profiles as they are then.
    fn lose_the_choice(f: &mut Fixture, rename: bool) -> Vec<Profile> {
        apply(f, by_name("work"), true);
        let config = f.dir.path().join("config");
        if rename {
            let profiles = config.join("profiles");
            std::fs::rename(profiles.join("work.toml"), profiles.join("office.toml")).unwrap();
        } else {
            std::fs::write(config.join("preferred.toml"), "[").unwrap();
        }
        f.profiles()
    }

    /// A layout that neither profile of [`two`] holds.
    fn new_layout() -> Layout {
        let mut layout = extended();
        layout
            .outputs
            .insert(MonitorId::Internal, settings(0, false));
        layout.outputs.insert(monitor(1), settings(1920, true));
        layout
    }

    #[test]
    fn a_lost_choice_among_several_profiles_saves_no_applied_or_confirmed_layout() {
        for rename in [false, true] {
            let mut f = two();
            let before = lose_the_choice(&mut f, rename);

            let applied = apply(&mut f, LayoutSource::Layout(new_layout()), true);
            assert_eq!(applied.saved, SaveResult::Off);
            assert!(
                matches!(applied.problems[..], [RecordProblem::Undecided(_)]),
                "{:?}",
                applied.problems
            );
            assert_eq!(f.profiles(), before);

            let trial = request(LayoutSource::Layout(new_layout()));
            f.engine.trial_apply(&mut f.backend, &trial).unwrap();
            let end = f.engine.confirm(&mut f.backend, OPEN).unwrap();
            assert!(
                matches!(
                    &end,
                    TrialEnd::Confirmed(SaveResult::Off, problems)
                        if matches!(problems[..], [RecordProblem::Undecided(_)])
                ),
                "{end:?}"
            );
            assert_eq!(f.profiles(), before);
        }
    }

    #[test]
    fn a_lost_choice_among_several_profiles_makes_save_and_replace_fail() {
        for rename in [false, true] {
            let mut f = two();
            let before = lose_the_choice(&mut f, rename);
            f.display.backend().apply(&extended_resolved()).unwrap();
            let outputs = f.backend.query().unwrap();

            for name in [None, Some("zulu")] {
                let saved = f.engine.save_current(&outputs, OPEN, name);
                assert!(
                    matches!(saved, Err(SaveCurrentError::Undecided(_))),
                    "{saved:?}"
                );
            }
            let script = "xrandr --output eDP-1 --mode 1920x1080 --pos 1920x0 --output DP-1 \
                          --primary --mode 1920x1080 --pos 0x0\n";
            let imported = f
                .engine
                .import_script(&outputs, OPEN, script, None, None, true);
            assert!(
                matches!(imported, Err(ImportError::Undecided(_))),
                "{imported:?}"
            );
            assert_eq!(f.profiles(), before);
        }
    }

    #[test]
    fn a_lost_choice_of_an_only_profile_is_saved_over() {
        let mut f = Fixture::new(laptop_only());
        f.create_profile("desk", f.fingerprint(), other());
        std::fs::write(f.dir.path().join("config/preferred.toml"), "[").unwrap();
        let applied = apply(&mut f, LayoutSource::Layout(extended()), true);
        assert_eq!(applied.saved, SaveResult::Replaced("desk".to_owned()));
    }

    /// Adds `aaa`, sorted before every other profile: the setup's profile stays `name` only
    /// if it was remembered.
    fn assert_remembered(f: &Fixture, name: &str) {
        f.create_profile("aaa", f.fingerprint(), other());
        assert_eq!(chosen(f).as_deref(), Some(name));
    }

    #[test]
    fn the_profile_an_apply_saves_the_layout_in_is_remembered() {
        let mut f = Fixture::new(laptop_only());
        let applied = apply(&mut f, LayoutSource::Layout(extended()), true);
        let SaveResult::Created(name) = applied.saved else {
            panic!("{:?}", applied.saved);
        };
        assert_remembered(&f, &name);
    }

    #[test]
    fn the_profile_save_writes_is_remembered() {
        let f = Fixture::new(laptop_only());
        let saved = f.save_current(Some("desk")).unwrap();
        assert_remembered(&f, &saved.profile);
    }

    #[test]
    fn the_profile_save_renames_is_remembered() {
        // Nothing chosen yet, so the rename has no choice to take along.
        let f = two();
        let saved = f.save_current(Some("zulu")).unwrap();
        assert_eq!(saved.renamed_from.as_deref(), Some("desk"));
        assert_remembered(&f, "zulu");
    }

    /// Collects what is logged.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn looks_say_once_that_the_chosen_profile_is_gone() {
        let mut f = two();
        apply(&mut f, by_name("work"), true);
        std::fs::remove_file(f.dir.path().join("config/profiles/work.toml")).unwrap();
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish();

        let guard = crate::testutil::capture_log(subscriber);
        for _ in 0..3 {
            let attempt = f.engine.apply_matching_gated(
                &mut f.backend,
                OPEN,
                &[],
                None,
                || false,
                || Some(()),
            );
            assert_eq!(attempt.setup.unwrap().profile.as_deref(), Some("desk"));
        }
        drop(guard);

        let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(logged.matches("`work`, is gone").count(), 1, "{logged}");
    }
}
