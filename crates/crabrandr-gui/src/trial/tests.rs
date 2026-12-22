use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::Mutex,
};

use crabrandr::protocol::{
    Call, ErrorBody, ErrorCode, HelloResult, PROTOCOL_VERSION, Request, Response, Target,
};
use crabrandr_core::{
    backend::{
        ApplyStep, DisplayBackend,
        fake::{FakeDisplay, Step},
    },
    model::{
        Connection, ConnectorName, Mode as VideoMode, Output, OutputConfig, OutputSettings,
        Position,
    },
    store::ProfileStore,
};
use iced::futures::StreamExt;
use serde_json::{Value, json};

use super::*;
use crate::{
    editor::Editor,
    session::tests::{Harness, harness},
};

/// Longest a test waits for the next update. Only a hang guard.
const HANG: Duration = Duration::from_secs(30);

async fn next(updates: &mut (impl Stream<Item = Update> + Unpin)) -> Update {
    tokio::time::timeout(HANG, updates.next())
        .await
        .expect("no update within the hang guard")
        .expect("the updates ended")
}

/// The monitors as the editor reads them, and its layout with `DP-1` moved to x = 100.
fn edited(session: &Session) -> (Vec<Monitor>, Layout) {
    let seen = editor::read(session).unwrap();
    let mut editor = Editor::default();
    editor.load(seen.clone());
    let mut layout = editor.layout();
    for config in layout.outputs.values_mut() {
        if let OutputConfig::Enabled(settings) = config {
            settings.position = Position { x: 100, y: 0 };
        }
    }
    (seen, layout)
}

/// Where `DP-1` is on the fake display now.
fn shown_at(h: &Harness) -> i32 {
    let outputs = h.display.backend().query().unwrap();
    let output = outputs
        .iter()
        .find(|output| output.connector == ConnectorName::new("DP-1"))
        .unwrap();
    output.current.settings().unwrap().position.x
}

/// Runs no hook: none is configured, and a test must never run a real one.
struct NoHooks;

impl crabrandr::hooks::ProcessRunner for NoHooks {
    fn run(
        &self,
        spec: &crabrandr::hooks::CommandSpec,
        _: Duration,
    ) -> std::io::Result<crabrandr::hooks::ProcessResult> {
        panic!("a hook was run: {spec:?}");
    }
}

/// A session like `h`'s, on its display, that runs no hooks.
fn session_of(h: &Harness) -> Session {
    let display = h.display.clone();
    Session {
        socket: h.session.socket.clone(),
        store_root: h.session.store_root.clone(),
        state_dir: h.session.state_dir.clone(),
        home: h.session.home.clone(),
        settings: h.session.settings.clone(),
        gui_scale: None,
        tray_icon_color: crabrandr_core::config::DEFAULT_TRAY_ICON_COLOR,
        hooks: h.session.hooks.clone(),
        connect: Box::new(move || Ok(Box::new(display.backend()))),
        lid: Box::new(|| None),
        runner: Box::new(|| Box::new(NoHooks)),
        watcher: crate::session::tests::idle_watcher(),
    }
}

/// Starts a trial of the edited layout on `h`'s session.
fn start_on(h: &Harness) -> impl Stream<Item = Update> + Unpin {
    let session = session_of(h);
    let (seen, layout) = edited(&session);
    Box::pin(start(Arc::new(session), seen, layout))
}

fn started(update: Update) -> (Arc<Control>, Instant, u32, Vec<String>) {
    match update {
        Update::Started {
            control,
            deadline,
            timeout_secs,
            warnings,
        } => (control, deadline, timeout_secs, warnings),
        other => panic!("not started: {other:?}"),
    }
}

fn ended(update: Update) -> Ended {
    match update {
        Update::Ended(ended) => ended,
        other => panic!("not ended: {other:?}"),
    }
}

fn refused(update: Update) -> Failure {
    match update {
        Update::Refused(failure) => failure,
        other => panic!("not refused: {other:?}"),
    }
}

/// A harness with no hooks configured.
fn quiet() -> Harness {
    let mut h = harness();
    h.session.hooks.pre_apply.clear();
    h.session.hooks.post_apply.clear();
    h
}

#[tokio::test]
async fn in_process_taking_back_brings_the_layout_before_back() {
    let h = quiet();
    let mut updates = start_on(&h);
    let (control, _, timeout_secs, warnings) = started(next(&mut updates).await);
    assert_eq!(
        (timeout_secs, warnings),
        (15, vec![NO_DAEMON_NOTE.to_owned()])
    );
    assert_eq!(shown_at(&h), 100);

    assert_eq!(control.revert(), Ok(Vec::new()));

    assert_eq!(ended(next(&mut updates).await), Ended::Reverted(Vec::new()));
    assert_eq!(shown_at(&h), 0);
    // Nothing was saved.
    let profiles = ProfileStore::new(&h.session.store_root).profiles().list();
    assert!(profiles.map_or(true, |listed| listed.items.is_empty()));
}

/// Starts a trial of the edited layout on `h`'s session, with `watcher` as its helper.
fn start_watched(
    h: &Harness,
    watcher: crate::session::WatcherCommand,
) -> impl Stream<Item = Update> + Unpin {
    let session = Session {
        watcher,
        ..session_of(h)
    };
    let (seen, layout) = edited(&session);
    Box::pin(start(Arc::new(session), seen, layout))
}

fn journal_left(h: &Harness) -> bool {
    crabrandr_core::recovery::ApplyJournal::new(&h.session.state_dir)
        .path()
        .exists()
}

#[tokio::test]
async fn in_process_nothing_is_applied_without_a_helper() {
    let h = quiet();
    let mut updates = start_watched(
        &h,
        Box::new(|| Ok(std::process::Command::new("/nonexistent/crabrandr-helper"))),
    );
    let failure = refused(next(&mut updates).await);
    assert!(
        failure.message.contains("cannot start the helper"),
        "{failure:?}"
    );
    assert!(
        failure.message.ends_with("nothing was applied"),
        "{failure:?}"
    );
    assert_eq!(shown_at(&h), 0);
    assert!(h.display.applied().is_empty() && !journal_left(&h));

    // One that ends before it is ready is no helper either.
    assert!(lock_comes_free(&h));
    let mut updates = start_watched(
        &h,
        Box::new(|| {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "exit 0"]);
            Ok(command)
        }),
    );
    let failure = refused(next(&mut updates).await);
    assert!(
        failure.message.contains("before it was ready"),
        "{failure:?}"
    );
    assert!(h.display.applied().is_empty() && !journal_left(&h));
}

/// Whether the apply lock of `h` can be taken within a second. A trial lets go of it at
/// once, but a process another test forks meanwhile shares the lock until it runs its
/// program.
fn lock_comes_free(h: &Harness) -> bool {
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        if apply_lock::try_take(&h.session.state_dir)
            .unwrap()
            .is_some()
        {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn in_process_no_trial_starts_while_another_process_holds_the_lock() {
    let h = quiet();
    let lock = apply_lock::try_take(&h.session.state_dir).unwrap().unwrap();
    let mut updates = start_on(&h);
    let failure = refused(next(&mut updates).await);
    assert_eq!(
        failure.message,
        format!("{}; nothing was applied", apply_lock::BUSY)
    );
    assert!(h.display.applied().is_empty());
    drop(lock);
}

#[tokio::test]
async fn in_process_the_lock_is_held_and_the_helper_told_once_the_trial_ends() {
    let h = quiet();
    let heard = h.dir.path().join("heard");
    let command = heard.clone();
    let mut updates = start_watched(
        &h,
        Box::new(move || Ok(crate::watch::tests::recording(&command))),
    );
    let (control, ..) = started(next(&mut updates).await);
    // Another apply waits for nothing: it is refused while the trial runs.
    assert!(
        apply_lock::try_take(&h.session.state_dir)
            .unwrap()
            .is_none()
    );
    assert_eq!(control.confirm(), Ok(Vec::new()));
    assert_eq!(ended(next(&mut updates).await), Ended::Confirmed);
    assert!(lock_comes_free(&h));
    // Told how long the trial of 15 s may take at most, then, once it ran, how long from
    // then on: never longer than the time left and one apply.
    let heard = crate::watch::tests::wait_for_end(&heard);
    let lines: Vec<&str> = heard.lines().collect();
    let session = session_of(&h);
    let bound = helper_bound(&session, Duration::from_secs(15));
    let editor = std::process::id();
    assert_eq!(
        lines[0],
        format!("editor {editor} bound {}", bound.as_millis())
    );
    let until: u128 = lines[1].strip_prefix("until ").unwrap().parse().unwrap();
    let longest = (Duration::from_secs(15) + longest_apply(&session)).as_millis();
    assert!(until <= longest && until > longest - 5_000, "{until}");
    assert_eq!(lines[2..], ["done", "end"]);
    assert_eq!(shown_at(&h), 100);
}

#[tokio::test]
async fn in_process_a_kept_layout_stays_and_is_saved() {
    let h = quiet();
    let mut updates = start_on(&h);
    let (control, ..) = started(next(&mut updates).await);

    assert_eq!(control.confirm(), Ok(Vec::new()));

    assert_eq!(ended(next(&mut updates).await), Ended::Confirmed);
    assert_eq!(shown_at(&h), 100);
    let profiles = ProfileStore::new(&h.session.store_root)
        .profiles()
        .list()
        .unwrap();
    assert_eq!(profiles.items.len(), 1);
}

#[tokio::test]
async fn in_process_the_layout_is_taken_back_when_the_time_is_up() {
    let mut h = quiet();
    h.session.settings.confirm_timeout = Duration::from_secs(1);
    let mut updates = start_on(&h);
    let (control, deadline, timeout_secs, _) = started(next(&mut updates).await);
    assert_eq!(timeout_secs, 1);
    assert!(deadline <= Instant::now() + Duration::from_secs(1));

    // Nobody asks: the worker keeps the deadline itself.
    assert_eq!(ended(next(&mut updates).await), Ended::TimedOut(Vec::new()));
    assert_eq!(shown_at(&h), 0);
    assert!(Instant::now() >= deadline);
    assert_eq!(
        control.confirm(),
        Err(Failure::plain("the trial has already ended"))
    );
}

#[tokio::test]
async fn in_process_dropping_the_control_takes_the_trial_back_before_it_returns() {
    let h = quiet();
    let mut updates = start_on(&h);
    let (control, ..) = started(next(&mut updates).await);
    assert_eq!(shown_at(&h), 100);

    // As unwinding after a panic in the window drops it.
    drop(control);

    assert_eq!(shown_at(&h), 0);
    assert_eq!(ended(next(&mut updates).await), Ended::Reverted(Vec::new()));
}

#[tokio::test]
async fn in_process_a_revert_that_fails_is_never_reported_as_taken_back() {
    let h = quiet();
    let mut updates = start_on(&h);
    let (control, ..) = started(next(&mut updates).await);
    let reason = "monitor unplugged";
    h.display.fail_apply_at(
        Step::on(ConnectorName::new("DP-1"), ApplyStep::Configure),
        reason,
    );

    let failure = control.revert().unwrap_err();

    let lines = failure.lines();
    assert!(lines[0].contains(reason), "{lines:?}");
    assert!(lines.contains(&"Output: DP-1".to_owned()), "{lines:?}");
    assert!(lines.contains(&"Step: configure".to_owned()), "{lines:?}");
    match ended(next(&mut updates).await) {
        Ended::RevertFailed(why) => assert!(why.contains(reason), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(shown_at(&h), 100);
}

#[tokio::test]
async fn in_process_a_revert_that_loses_the_display_leaves_the_screen_unknown() {
    let h = quiet();
    let mut updates = start_on(&h);
    let (control, ..) = started(next(&mut updates).await);
    h.display
        .drop_connection_at(Step::on(ConnectorName::new("DP-1"), ApplyStep::Configure));

    let lines = control.revert().unwrap_err().lines();

    assert_eq!(
        lines[1..],
        [
            "Output: unknown",
            "Step: unknown",
            "The connection to the display was lost: what the screen shows is unknown.",
        ]
    );
    // Not "still shown": nobody knows, and the record stays for the next recovery.
    assert!(matches!(
        ended(next(&mut updates).await),
        Ended::RevertPending(_)
    ));
    let record = h
        .session
        .state_dir
        .join(crabrandr_core::recovery::JOURNAL_FILE);
    assert!(record.exists(), "the record of the trial is gone");
}

/// A backend on `display` that calls `then` once an apply failed and so did its rollback,
/// before the engine's recovery runs.
struct AfterRollbackFailure {
    inner: crabrandr_core::backend::fake::FakeBackend,
    display: crabrandr_core::backend::fake::FakeDisplay,
    then: fn(&crabrandr_core::backend::fake::FakeDisplay),
}

impl DisplayBackend for AfterRollbackFailure {
    fn query(&self) -> Result<Vec<crabrandr_core::model::Output>, BackendError> {
        self.inner.query()
    }

    fn capabilities(
        &self,
    ) -> Result<
        std::collections::BTreeMap<ConnectorName, crabrandr_core::model::Capabilities>,
        BackendError,
    > {
        self.inner.capabilities()
    }

    fn apply(&mut self, layout: &crabrandr_core::model::ResolvedLayout) -> Result<(), ApplyError> {
        let result = self.inner.apply(layout);
        if matches!(result, Err(ApplyError::RollbackFailed { .. })) {
            (self.then)(&self.display);
        }
        result
    }

    fn subscribe(&self) -> Result<crabrandr_core::backend::EventReceiver, BackendError> {
        self.inner.subscribe()
    }
}

/// A backend that sets `then` after a successful apply.
struct AfterApply<B> {
    inner: B,
    then: Arc<std::sync::atomic::AtomicBool>,
}

impl<B: DisplayBackend> DisplayBackend for AfterApply<B> {
    fn query(&self) -> Result<Vec<crabrandr_core::model::Output>, BackendError> {
        self.inner.query()
    }

    fn apply(&mut self, layout: &crabrandr_core::model::ResolvedLayout) -> Result<(), ApplyError> {
        self.inner.apply(layout)?;
        self.then.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn subscribe(&self) -> Result<crabrandr_core::backend::EventReceiver, BackendError> {
        self.inner.subscribe()
    }
}

/// Starts a trial on `h`'s display whose take-back fails on DP-1 and whose rollback fails
/// too; `then` runs on the display right after that, before the recovery.
fn start_failing_back(
    h: &Harness,
    then: fn(&crabrandr_core::backend::fake::FakeDisplay),
) -> impl Stream<Item = Update> + Unpin {
    let mut session = session_of(h);
    let display = h.display.clone();
    session.connect = Box::new(move || {
        Ok(Box::new(AfterRollbackFailure {
            inner: display.backend(),
            display: display.clone(),
            then,
        }))
    });
    let (seen, layout) = edited(&session);
    Box::pin(start(Arc::new(session), seen, layout))
}

fn arm_failing_back(h: &Harness) {
    h.display.fail_apply_at(
        Step::on(ConnectorName::new("DP-1"), ApplyStep::Configure),
        "monitor unplugged",
    );
    h.display.fail_rollback("the rollback says no");
}

fn record_of(h: &Harness) -> std::path::PathBuf {
    h.session
        .state_dir
        .join(crabrandr_core::recovery::JOURNAL_FILE)
}

#[tokio::test]
async fn in_process_a_take_back_the_recovery_completed_is_taken_back_with_a_warning() {
    let h = quiet();
    let mut updates = start_failing_back(&h, |_| {});
    let (control, ..) = started(next(&mut updates).await);
    arm_failing_back(&h);

    assert_eq!(control.revert(), Ok(Vec::new()));

    match ended(next(&mut updates).await) {
        Ended::Reverted(warnings) => {
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("the rollback says no"), "{warnings:?}");
            assert!(warnings[0].contains("the trial back"), "{warnings:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(shown_at(&h), 0);
    assert!(!record_of(&h).exists(), "the record of the trial stays");
}

#[tokio::test]
async fn in_process_a_late_take_back_the_recovery_completed_is_timed_out() {
    let mut h = quiet();
    h.session.settings.confirm_timeout = Duration::from_secs(1);
    let mut updates = start_failing_back(&h, |_| {});
    let (_control, ..) = started(next(&mut updates).await);
    arm_failing_back(&h);

    // Nobody asks: the timer takes it back.
    match ended(next(&mut updates).await) {
        Ended::TimedOut(warnings) => assert_eq!(warnings.len(), 1, "{warnings:?}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(shown_at(&h), 0);
}

#[tokio::test]
async fn in_process_a_recovery_that_loses_the_display_leaves_the_revert_pending() {
    let h = quiet();
    let mut updates = start_failing_back(&h, |display| display.drop_connection());
    let (control, ..) = started(next(&mut updates).await);
    arm_failing_back(&h);

    let lines = control.revert().unwrap_err().lines();

    assert_eq!(lines.last().map(String::as_str), Some(SCREEN_UNKNOWN));
    assert!(
        !lines.iter().any(|line| line.contains("is back")),
        "{lines:?}"
    );
    assert!(matches!(
        ended(next(&mut updates).await),
        Ended::RevertPending(_)
    ));
    assert!(record_of(&h).exists(), "the record of the trial is gone");
}

#[tokio::test]
async fn in_process_a_recovery_that_fails_leaves_the_screen_unsure() {
    let h = quiet();
    let mut updates = start_failing_back(&h, |display| {
        display.fail_apply_at(
            Step::on(ConnectorName::new("DP-1"), ApplyStep::Configure),
            "still unplugged",
        );
    });
    let (control, ..) = started(next(&mut updates).await);
    arm_failing_back(&h);

    let lines = control.revert().unwrap_err().lines();

    assert_eq!(lines.last().map(String::as_str), Some(SCREEN_UNSURE));
    assert!(
        !lines.iter().any(|line| line.contains("is back")),
        "{lines:?}"
    );
    match ended(next(&mut updates).await) {
        Ended::RevertUnsure(why, record) => {
            assert!(why.contains("still unplugged"), "{why}");
            assert_eq!(record, Record::Gone);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn in_process_a_failed_take_back_that_lit_a_dark_screen_is_not_said_to_show_the_trial() {
    let h = quiet();
    let mut updates = start_on(&h);
    let (control, ..) = started(next(&mut updates).await);
    h.display.switch_off_all();
    h.display.fail_apply_at(
        Step::on(ConnectorName::new("DP-1"), ApplyStep::Configure),
        "monitor unplugged",
    );

    let lines = control.revert().unwrap_err().lines();

    assert_eq!(lines.last().map(String::as_str), Some(SCREEN_UNSURE));
    match ended(next(&mut updates).await) {
        Ended::RevertUnsure(why, record) => {
            assert!(why.contains("switched on"), "{why}");
            assert_eq!(record, Record::Gone);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn in_process_an_unsure_screen_whose_record_stays_says_so() {
    let h = quiet();
    let mut updates = start_failing_back(&h, |display| {
        display.fail_apply_at(
            Step::on(ConnectorName::new("DP-1"), ApplyStep::Configure),
            "still unplugged",
        );
        display.fail_rollback("still no");
    });
    let (control, ..) = started(next(&mut updates).await);
    arm_failing_back(&h);

    control.revert().unwrap_err();

    match ended(next(&mut updates).await) {
        Ended::RevertUnsure(_, record) => assert_eq!(record, Record::Stays),
        other => panic!("{other:?}"),
    }
    assert!(record_of(&h).exists());
}

#[test]
fn a_record_is_gone_stays_or_is_unknown() {
    let h = quiet();
    let state = &h.session.state_dir;
    assert_eq!(record_left(state), Record::Gone);
    std::fs::create_dir_all(state).unwrap();
    std::fs::write(record_of(&h), "not a record").unwrap();
    assert_eq!(record_left(state), Record::Gone);
    std::fs::remove_file(record_of(&h)).unwrap();
    std::fs::create_dir(record_of(&h)).unwrap();
    assert_eq!(record_left(state), Record::Unknown);
}

#[tokio::test]
async fn in_process_a_late_confirm_whose_take_back_fails_says_the_trial_is_still_shown() {
    let mut h = quiet();
    h.session.settings.confirm_timeout = Duration::from_secs(1);
    let mut session = session_of(&h);
    // Once the trial is on, the trial's thread reads the lid before it waits for a
    // request: held there past the deadline, it finds the confirmation before the timer.
    let on = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hold = Arc::clone(&on);
    let lid = session.lid;
    session.lid = Box::new(move || {
        if hold.swap(false, std::sync::atomic::Ordering::SeqCst) {
            thread::sleep(Duration::from_secs(3));
        }
        lid()
    });
    let display = h.display.clone();
    let arm = Arc::clone(&on);
    session.connect = Box::new(move || {
        Ok(Box::new(AfterApply {
            inner: display.backend(),
            then: Arc::clone(&arm),
        }))
    });
    let (seen, layout) = edited(&session);
    let mut updates = Box::pin(start(Arc::new(session), seen, layout));
    let (control, deadline, ..) = started(next(&mut updates).await);
    h.display.fail_apply_at(
        Step::on(ConnectorName::new("DP-1"), ApplyStep::Configure),
        "monitor unplugged",
    );

    let lines = control.confirm().unwrap_err().lines();

    assert!(Instant::now() >= deadline);
    assert_eq!(lines.last().map(String::as_str), Some(SCREEN_TRIAL_SHOWN));
    assert!(
        !lines.iter().any(|line| line.contains("too late")),
        "{lines:?}"
    );
    match ended(next(&mut updates).await) {
        Ended::RevertFailed(why) => assert!(why.contains("monitor unplugged"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(shown_at(&h), 100);
    assert!(!record_of(&h).exists());
}

#[test]
fn a_recovery_that_had_to_light_an_output_itself_still_took_the_trial_back() {
    let error = EngineError::Apply {
        error: ApplyError::RollbackFailed {
            output: None,
            step: ApplyStep::ScreenSize,
            reason: "no".to_owned(),
            rollback_reason: "no again".to_owned(),
        },
        recovery: Some(Box::new(Ok(RecoveryReport {
            record: Some(RecordOutcome::PreviousShown),
            rescue: Some(crabrandr::engine::Rescue {
                output: ConnectorName::new("DP-1"),
                result: Ok(()),
            }),
            record_problem: None,
        }))),
        record_problem: None,
    };

    let (_, ended) = take_back_failed(&error, false, Record::Gone);

    match ended {
        Ended::Reverted(warnings) => {
            assert!(warnings[0].contains("switched on DP-1"), "{warnings:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn only_a_refused_layout_is_said_to_have_failed_before_the_first_step() {
    let failure = |rollback| {
        Failure {
            message: "no".to_owned(),
            detail: Some(ApplyFailure {
                rollback,
                ..ApplyFailure::REFUSED
            }),
            screen: None,
        }
        .lines()
    };
    assert_eq!(
        failure(Rollback::NotNeeded)[1..3],
        [
            "Output: none, the failure belongs to no single output",
            "Step: none, the layout was refused before the first step",
        ]
    );
    for rollback in [Rollback::Unknown, Rollback::Failed, Rollback::Succeeded] {
        assert_eq!(
            failure(rollback)[1..3],
            ["Output: unknown", "Step: unknown"],
            "{rollback:?}"
        );
    }
}

#[tokio::test]
async fn a_trial_whose_thread_panics_still_ends() {
    let h = quiet();
    let mut session = session_of(&h);
    let (seen, layout) = edited(&session);
    // The monitors are read again first; the apply's own connection panics.
    let display = h.display.clone();
    let calls = std::sync::atomic::AtomicUsize::new(0);
    session.connect = Box::new(move || {
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
            panic!("a bug in the backend");
        }
        Ok(Box::new(display.backend()))
    });
    let mut updates = Box::pin(start(Arc::new(session), seen, layout));

    assert_eq!(
        ended(next(&mut updates).await),
        Ended::Lost(STOPPED.to_owned())
    );
    assert_eq!(shown_at(&h), 0);
}

#[tokio::test]
async fn in_process_a_layout_larger_than_the_screen_may_be_is_refused_and_said_so() {
    let h = quiet();
    h.display.set_max_screen_size(1000, 1000);
    let mut updates = start_on(&h);

    let failure = refused(next(&mut updates).await);

    assert_eq!(failure.detail, Some(ApplyFailure::REFUSED));
    let lines = failure.lines();
    assert!(lines[0].contains("rejected"), "{lines:?}");
    assert_eq!(
        lines[1..],
        [
            "Output: none, the failure belongs to no single output",
            "Step: none, the layout was refused before the first step",
            "Nothing was changed.",
        ]
    );
    assert!(h.display.applied().is_empty());
}

#[tokio::test]
async fn in_process_a_step_that_fails_names_the_output_and_the_step() {
    let h = quiet();
    h.display.fail_apply_at(
        Step::on(ConnectorName::new("DP-1"), ApplyStep::Configure),
        "no CRTC left",
    );
    let mut updates = start_on(&h);

    let lines = refused(next(&mut updates).await).lines();

    assert!(lines[0].contains("no CRTC left"), "{lines:?}");
    assert_eq!(
        lines[1..],
        [
            "Output: DP-1",
            "Step: configure",
            "The layout from before is back."
        ]
    );
    assert_eq!(shown_at(&h), 0);
}

#[tokio::test]
async fn in_process_a_layout_for_other_monitors_is_refused_before_any_step() {
    let h = quiet();
    let session = session_of(&h);
    let (seen, mut layout) = edited(&session);
    let elsewhere = crabrandr_core::model::MonitorId::Edid(
        crabrandr_core::model::EdidHash::from_hex(&"ab".repeat(32)).unwrap(),
    );
    let config = *layout.outputs.values().next().unwrap();
    layout.outputs.insert(elsewhere, config);
    let mut updates = Box::pin(start(Arc::new(session), seen, layout));

    let failure = refused(next(&mut updates).await);

    assert!(failure.message.contains("not connected"), "{failure:?}");
    assert_eq!(failure.detail, Some(ApplyFailure::REFUSED));
    assert!(h.display.applied().is_empty());
}

#[tokio::test]
async fn a_setup_that_changed_since_it_was_read_is_not_applied() {
    let h = quiet();
    let session = Arc::new(session_of(&h));
    let (mut seen, layout) = edited(&session);
    let now = seen.clone();
    seen[0].modes.clear();

    let mut updates = Box::pin(start(session, seen, layout));

    match next(&mut updates).await {
        Update::SetupChanged(monitors) => assert_eq!(monitors, now),
        other => panic!("{other:?}"),
    }
    assert!(h.display.applied().is_empty());
}

/// An undock between the editor's reading and its apply (R-GUI-8): the layout made for
/// the docked setup is not applied to the setup without the dock, whichever monitors it
/// names.
#[tokio::test]
async fn a_layout_made_before_an_undock_is_not_applied_after_it() {
    let h = quiet();
    let dock = ConnectorName::new("HDMI-1");
    let mode = crabrandr_core::model::Mode {
        width: 1280,
        height: 720,
        refresh: None,
        interlaced: false,
    };
    h.display.connect(crabrandr_core::model::Output {
        connector: dock.clone(),
        connection: crabrandr_core::model::Connection::Connected,
        modes: vec![mode],
        preferred_mode: Some(mode),
        current: OutputConfig::Disabled,
        edid: None,
    });
    let session = Arc::new(session_of(&h));
    let (seen, docked) = edited(&session);
    assert_eq!(seen.len(), 2);
    h.display.disconnect(&dock);
    let mut undocked = docked.clone();
    undocked.outputs.retain(|id, _| *id == seen[0].monitor);

    for layout in [docked, undocked] {
        let mut updates = Box::pin(start(Arc::clone(&session), seen.clone(), layout));
        match next(&mut updates).await {
            Update::SetupChanged(monitors) => assert_eq!(monitors.len(), 1),
            other => panic!("{other:?}"),
        }
    }
    assert!(h.display.applied().is_empty());
}

#[test]
fn only_the_setup_counts_as_a_change_not_the_settings() {
    let h = quiet();
    let seen = editor::read(&h.session).unwrap();
    let mut moved = seen.clone();
    moved[0].config = OutputConfig::Disabled;
    assert!(!setup_changed(&seen, &moved));
    let mut other = seen.clone();
    other[0].connector = ConnectorName::new("HDMI-1");
    assert!(setup_changed(&seen, &other));
    assert!(setup_changed(&seen, &[]));
}

#[test]
fn the_timeout_asked_for_is_the_configured_one_within_the_limits() {
    let mut h = quiet();
    for (configured, asked) in [(15, 15), (0, 1), (180, 180), (181, 180), (u64::MAX, 180)] {
        h.session.settings.confirm_timeout = Duration::from_secs(configured);
        assert_eq!(requested_timeout(&h.session), asked, "{configured}");
    }
}

#[test]
fn a_confirmation_too_late_is_a_trial_timed_out() {
    let reverted = |reason| TrialEnd::Reverted {
        reason,
        record_problem: None,
    };
    let (answer, ended) = settle(
        Ok(reverted(RevertReason::Expired)),
        true,
        true,
        Record::Gone,
    );
    assert_eq!(ended, Some(Ended::TimedOut(Vec::new())));
    assert_eq!(answer, Err(Failure::plain("too late: the time was up")));
    let (answer, ended) = settle(
        Ok(reverted(RevertReason::Requested)),
        true,
        false,
        Record::Gone,
    );
    assert_eq!(
        (answer, ended),
        (Ok(Vec::new()), Some(Ended::Reverted(Vec::new())))
    );
}

#[test]
fn a_failure_that_leaves_the_trial_running_does_not_end_it() {
    let error = EngineError::Journal(crabrandr_core::recovery::JournalError::Invalid(
        "disk full".to_owned(),
    ));
    let (answer, ended) = settle(Err(error), false, false, Record::Stays);
    assert!(answer.is_err());
    assert_eq!(ended, None);
}

/// What the stand-in daemon does with a request other than `hello` and `subscribe`: the
/// answer, and the events to send to subscribers first.
type Respond = dyn Fn(&Call) -> (Result<Value, ErrorBody>, Vec<Value>) + Send + Sync;

/// A daemon that answers as told and sends events to its subscribers.
struct Scripted {
    calls: Arc<Mutex<Vec<Call>>>,
    subscribers: Arc<Mutex<Vec<UnixStream>>>,
}

impl Scripted {
    fn start(socket: &Path, respond: Box<Respond>) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let subscribers = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
        let respond = Arc::new(respond);
        let (seen, subscribed) = (calls.clone(), subscribers.clone());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let (seen, subscribed, respond) =
                    (seen.clone(), subscribed.clone(), respond.clone());
                thread::spawn(move || serve(stream, &seen, &subscribed, &*respond));
            }
        });
        Self { calls, subscribers }
    }

    /// Sends `event` to every subscriber.
    fn send(&self, event: &Value) {
        broadcast(&self.subscribers, event);
    }

    /// Closes every subscriber's connection.
    fn drop_subscribers(&self) {
        for stream in self.subscribers.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

fn write_line(mut stream: &UnixStream, value: &Value) {
    let mut line = serde_json::to_vec(value).unwrap();
    line.push(b'\n');
    let _ = stream.write_all(&line);
}

fn broadcast(subscribers: &Mutex<Vec<UnixStream>>, event: &Value) {
    for stream in subscribers.lock().unwrap().iter() {
        write_line(stream, event);
    }
}

fn serve(
    stream: UnixStream,
    calls: &Mutex<Vec<Call>>,
    subscribers: &Mutex<Vec<UnixStream>>,
    respond: &Respond,
) {
    for line in BufReader::new(stream.try_clone().unwrap()).lines() {
        let Ok(line) = line else { return };
        let request: Request = serde_json::from_str(&line).unwrap();
        let answer = match &request.call {
            Call::Hello(_) => Ok(serde_json::to_value(HelloResult {
                version: PROTOCOL_VERSION,
                daemon: "test".to_owned(),
                apply_bound_ms: None,
            })
            .unwrap()),
            Call::Subscribe(_) => {
                // Under the lock, so that no event comes between these lines.
                let mut subscribers = subscribers.lock().unwrap();
                let answer = Response::Ok {
                    id: request.id,
                    result: json!({}),
                };
                write_line(&stream, &serde_json::to_value(answer).unwrap());
                // An earlier trial's end, which must not be taken for this one's.
                write_line(
                    &stream,
                    &json!({"event": "trial_ended", "outcome": "reverted"}),
                );
                subscribers.push(stream.try_clone().unwrap());
                continue;
            }
            call => {
                calls.lock().unwrap().push(call.clone());
                let (answer, events) = respond(call);
                for event in &events {
                    broadcast(subscribers, event);
                }
                answer
            }
        };
        let response = match answer {
            Ok(result) => Response::Ok {
                id: request.id,
                result,
            },
            Err(error) => Response::Err {
                id: Some(request.id),
                error,
            },
        };
        write_line(&stream, &serde_json::to_value(response).unwrap());
    }
}

fn error(code: ErrorCode, message: &str, data: Option<Value>) -> ErrorBody {
    ErrorBody {
        code,
        message: message.to_owned(),
        data,
    }
}

/// A daemon that starts trials of `timeout_secs` and ends them with `outcome` (and
/// `message`) when asked to keep or take back.
fn trial_daemon(h: &Harness, timeout_secs: u32, end: Value) -> Scripted {
    Scripted::start(
        h.session.socket.as_deref().unwrap(),
        Box::new(move |call| match call {
            Call::TrialApply(_) => (
                Ok(json!({ "timeout_secs": timeout_secs })),
                vec![json!({"event": "trial_started", "timeout_secs": timeout_secs})],
            ),
            Call::Confirm(_) | Call::Revert(_) => (Ok(json!({})), vec![end.clone()]),
            _ => (Err(error(ErrorCode::Unknown, "unexpected", None)), vec![]),
        }),
    )
}

#[tokio::test]
async fn through_the_daemon_the_countdown_is_the_one_it_answered() {
    let h = quiet();
    let daemon = trial_daemon(&h, 7, json!({}));
    let before = Instant::now();
    let mut updates = start_on(&h);

    let (_, deadline, timeout_secs, _) = started(next(&mut updates).await);

    assert_eq!(timeout_secs, 7);
    assert!(deadline >= before + Duration::from_secs(7));
    assert!(deadline <= Instant::now() + Duration::from_secs(7));
    // It asked for the configured timeout, with the editor's layout.
    let (seen, layout) = edited(&h.session);
    assert_eq!(
        daemon.calls(),
        [Call::TrialApply(crabrandr::protocol::TrialApplyParams {
            target: Target::Layout { layout },
            timeout_secs: 15,
            expect: Some(expected(&seen)),
        })]
    );
    assert!(h.display.applied().is_empty());
}

/// R-PROF-1: what the daemon says of a replaced panel mode is a warning of the start; a
/// daemon that says nothing, as one older than the field, gives none.
#[tokio::test]
async fn through_the_daemon_a_replaced_panel_mode_is_said_as_the_trial_starts() {
    let h = quiet();
    let _daemon = Scripted::start(
        h.session.socket.as_deref().unwrap(),
        Box::new(|_| {
            (
                Ok(json!({"timeout_secs": 15, "panel_modes": ["eDP-1: replaced"]})),
                Vec::new(),
            )
        }),
    );
    let mut updates = start_on(&h);

    let (.., warnings) = started(next(&mut updates).await);

    assert_eq!(warnings, ["eDP-1: replaced"]);
}

#[tokio::test]
async fn through_an_older_daemon_no_panel_mode_is_said() {
    let h = quiet();
    let _daemon = trial_daemon(&h, 15, json!({}));
    let mut updates = start_on(&h);

    let (.., warnings) = started(next(&mut updates).await);

    assert_eq!(warnings, Vec::<String>::new());
}

#[tokio::test]
async fn in_process_a_replaced_panel_mode_is_said_as_the_trial_starts() {
    let mut h = quiet();
    let mode = |width, height| VideoMode {
        width,
        height,
        refresh: None,
        interlaced: false,
    };
    let panel = OutputConfig::Enabled(OutputSettings {
        mode: mode(1920, 1080).into(),
        position: Position { x: 0, y: 0 },
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary: true,
    });
    h.display = FakeDisplay::new([Output {
        connector: ConnectorName::new("eDP-1"),
        connection: Connection::Connected,
        modes: vec![mode(1920, 1080)],
        preferred_mode: Some(mode(1920, 1080)),
        current: panel,
        edid: None,
    }]);
    let display = h.display.clone();
    h.session.connect = Box::new(move || Ok(Box::new(display.backend())));
    // A profile of this setup made on a laptop with a 2560x1440 panel.
    let engine = Engine::new(
        &h.session.store_root,
        &h.session.state_dir,
        h.session.settings.clone(),
        Box::new(SystemClock),
    );
    let outputs = h.display.backend().query().unwrap();
    engine.save_current(&outputs, None, Some("desk")).unwrap();
    let store = ProfileStore::new(&h.session.store_root);
    let mut stored = store.profiles().load("desk").unwrap();
    for config in stored.value.layout.outputs.values_mut() {
        if let OutputConfig::Enabled(settings) = config {
            settings.mode = mode(2560, 1440).into();
        }
    }
    store.profiles().save(&mut stored).unwrap();
    let mut session = session_of(&h);
    let display = h.display.clone();
    session.connect = Box::new(move || Ok(Box::new(display.backend())));
    let seen = editor::read(&session).unwrap();
    let source = LayoutSource::Profile("desk".to_owned());
    let mut updates = Box::pin(start_source(Arc::new(session), seen, source));

    let (control, _, _, warnings) = started(next(&mut updates).await);

    let [replaced, note] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    assert!(
        replaced.starts_with("eDP-1: mode 2560x1440") && replaced.ends_with("unchanged"),
        "{replaced}"
    );
    assert_eq!(note, NO_DAEMON_NOTE);
    assert_eq!(control.revert(), Ok(Vec::new()));
    ended(next(&mut updates).await);
}

#[tokio::test]
async fn through_the_daemon_a_saved_profile_is_tried_by_name() {
    let h = quiet();
    let daemon = trial_daemon(&h, 15, json!({}));
    let seen = editor::read(&h.session).unwrap();
    let source = LayoutSource::Profile("desk".to_owned());
    let mut updates = Box::pin(start_source(Arc::new(session_of(&h)), seen.clone(), source));

    started(next(&mut updates).await);

    assert_eq!(
        daemon.calls(),
        [Call::TrialApply(crabrandr::protocol::TrialApplyParams {
            target: Target::Profile {
                name: "desk".to_owned()
            },
            timeout_secs: 15,
            expect: Some(expected(&seen)),
        })]
    );
}

#[tokio::test]
async fn through_the_daemon_a_countdown_longer_than_the_limit_is_cut_to_it() {
    let h = quiet();
    let _daemon = trial_daemon(&h, 600, json!({}));
    let mut updates = start_on(&h);
    let (_, deadline, timeout_secs, _) = started(next(&mut updates).await);
    assert_eq!(timeout_secs, MAX_TIMEOUT_SECS);
    assert!(deadline <= Instant::now() + Duration::from_secs(180));
}

#[tokio::test]
async fn through_the_daemon_the_end_is_what_the_daemon_said() {
    let cases = [
        (json!({"outcome": "confirmed"}), Ended::Confirmed),
        (json!({"outcome": "reverted"}), Ended::Reverted(Vec::new())),
        (json!({"outcome": "timed_out"}), Ended::TimedOut(Vec::new())),
        (
            json!({"outcome": "revert_failed", "message": "DP-2 is gone"}),
            Ended::RevertFailed("DP-2 is gone".to_owned()),
        ),
        (
            json!({"outcome": "revert_failed"}),
            Ended::RevertFailed("the daemon did not say why".to_owned()),
        ),
        (json!({"outcome": "exploded"}), Ended::Unknown),
    ];
    for (mut end, expected) in cases {
        end["event"] = json!("trial_ended");
        let h = quiet();
        let _daemon = trial_daemon(&h, 15, end.clone());
        let mut updates = start_on(&h);
        let (control, ..) = started(next(&mut updates).await);

        assert_eq!(control.revert(), Ok(Vec::new()), "{end}");

        assert_eq!(ended(next(&mut updates).await), expected, "{end}");
    }
}

#[tokio::test]
async fn through_the_daemon_the_end_comes_without_a_request_when_the_time_is_up() {
    let h = quiet();
    let daemon = trial_daemon(&h, 1, json!({}));
    let mut updates = start_on(&h);
    started(next(&mut updates).await);

    daemon.send(&json!({"event": "applied", "by": "daemon", "profile": null}));
    daemon.send(&json!({"event": "trial_ended", "outcome": "timed_out"}));

    assert_eq!(ended(next(&mut updates).await), Ended::TimedOut(Vec::new()));
}

#[tokio::test]
async fn through_the_daemon_a_late_confirmation_is_refused_and_the_end_is_the_daemons() {
    let h = quiet();
    let _daemon = Scripted::start(
        h.session.socket.as_deref().unwrap(),
        Box::new(|call| match call {
            Call::TrialApply(_) => (
                Ok(json!({"timeout_secs": 1})),
                vec![json!({"event": "trial_started", "timeout_secs": 1})],
            ),
            _ => (
                Err(error(
                    ErrorCode::InvalidState,
                    "the confirmation came too late",
                    None,
                )),
                vec![json!({"event": "trial_ended", "outcome": "timed_out"})],
            ),
        }),
    );
    let mut updates = start_on(&h);
    let (control, ..) = started(next(&mut updates).await);

    assert_eq!(
        control.confirm(),
        Err(Failure::plain("the confirmation came too late"))
    );
    assert_eq!(ended(next(&mut updates).await), Ended::TimedOut(Vec::new()));
}

#[tokio::test]
async fn through_the_daemon_a_failed_apply_names_the_output_and_the_step() {
    let h = quiet();
    let daemon = Scripted::start(
        h.session.socket.as_deref().unwrap(),
        Box::new(|_| {
            let data = json!({"output": "DP-1", "step": "configure", "rollback": "failed"});
            (
                Err(error(ErrorCode::ApplyFailed, "no CRTC left", Some(data))),
                vec![],
            )
        }),
    );
    let mut updates = start_on(&h);

    let lines = refused(next(&mut updates).await).lines();

    assert_eq!(
        lines,
        [
            "no CRTC left",
            "Output: DP-1",
            "Step: configure",
            "Restoring the layout from before failed too: the layout may be partly applied.",
        ]
    );
    assert_eq!(daemon.calls().len(), 1);
}

#[tokio::test]
async fn through_the_daemon_a_lost_connection_is_not_taken_for_an_end() {
    let h = quiet();
    let daemon = trial_daemon(&h, 15, json!({}));
    let mut updates = start_on(&h);
    started(next(&mut updates).await);

    daemon.drop_subscribers();

    match ended(next(&mut updates).await) {
        // What a daemon that stopped does with the trial is said (R-DMN-8).
        Ended::Lost(why) => assert!(why.ends_with(DAEMON_GONE), "{why}"),
        end => panic!("{end:?}"),
    }
}

#[test]
fn a_failure_without_an_apply_is_its_message_alone() {
    assert_eq!(Failure::plain("no").lines(), ["no"]);
    let unknown = Failure {
        message: "lost".to_owned(),
        detail: Some(ApplyFailure {
            output: Some("DP-1".to_owned()),
            step: Some("primary".to_owned()),
            rollback: Rollback::Unknown,
        }),
        screen: None,
    };
    assert_eq!(
        unknown.lines()[3],
        "The connection to the display was lost: what the screen shows is unknown."
    );
}

/// A monitor that came after the editor's re-read and before the apply, here plugged in by
/// a `pre_apply` hook: the layout made without it is not applied, and the editor is given
/// the monitors now (R-GUI-8).
#[tokio::test]
async fn in_process_a_monitor_plugged_in_right_before_the_apply_is_not_switched_off() {
    struct Plugs(crabrandr_core::backend::fake::FakeDisplay);
    impl crabrandr::hooks::ProcessRunner for Plugs {
        fn run(
            &self,
            _: &crabrandr::hooks::CommandSpec,
            _: Duration,
        ) -> std::io::Result<crabrandr::hooks::ProcessResult> {
            self.0.connect(dock());
            Ok(crabrandr::hooks::ProcessResult {
                finish: crabrandr::hooks::Finish::Exited(Some(0)),
                stdout: Vec::new(),
                stderr: Vec::new(),
                truncated: false,
            })
        }
    }
    let h = quiet();
    let mut session = session_of(&h);
    session.hooks.pre_apply = vec!["pre".into()];
    let display = h.display.clone();
    session.runner = Box::new(move || Box::new(Plugs(display.clone())));
    let (seen, layout) = edited(&session);
    let mut updates = Box::pin(start(Arc::new(session), seen.clone(), layout));

    match next(&mut updates).await {
        Update::SetupChanged(monitors) => assert_eq!(monitors.len(), seen.len() + 1),
        other => panic!("{other:?}"),
    }
    assert!(h.display.applied().is_empty());
    assert!(!journal_left(&h));
}

/// A monitor of HDMI-1, not connected in the harness.
fn dock() -> crabrandr_core::model::Output {
    let mode = crabrandr_core::model::Mode {
        width: 1280,
        height: 720,
        refresh: None,
        interlaced: false,
    };
    crabrandr_core::model::Output {
        connector: ConnectorName::new("HDMI-1"),
        connection: crabrandr_core::model::Connection::Connected,
        modes: vec![mode],
        preferred_mode: Some(mode),
        current: OutputConfig::Disabled,
        edid: None,
    }
}

/// The daemon found other monitors than those sent, as a dock came after the window's
/// re-read: the editor is given the monitors now.
#[tokio::test]
async fn through_the_daemon_a_setup_changed_answer_hands_the_monitors_now_back() {
    let h = quiet();
    let display = h.display.clone();
    let daemon = Scripted::start(
        h.session.socket.as_deref().unwrap(),
        Box::new(move |call| match call {
            Call::TrialApply(_) => {
                display.connect(dock());
                (
                    Err(error(ErrorCode::SetupChanged, "the monitors changed", None)),
                    vec![],
                )
            }
            _ => (Err(error(ErrorCode::Unknown, "unexpected", None)), vec![]),
        }),
    );
    let mut updates = start_on(&h);
    match next(&mut updates).await {
        Update::SetupChanged(monitors) => {
            assert!(monitors.iter().any(|m| m.connector.as_str() == "HDMI-1"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(daemon.calls().len(), 1);
    assert!(h.display.applied().is_empty());
}

/// A daemon older than `expect` refuses the field: nothing is applied, and the user is told
/// why.
#[tokio::test]
async fn through_an_older_daemon_that_refuses_expect_nothing_is_applied() {
    let h = quiet();
    let daemon = Scripted::start(
        h.session.socket.as_deref().unwrap(),
        Box::new(|call| match call {
            Call::TrialApply(_) => (
                Err(error(
                    ErrorCode::InvalidParams,
                    "unknown field `expect`",
                    None,
                )),
                vec![],
            ),
            _ => (Err(error(ErrorCode::Unknown, "unexpected", None)), vec![]),
        }),
    );
    let mut updates = start_on(&h);
    let failure = refused(next(&mut updates).await);
    assert!(
        failure.message.contains("nothing was applied"),
        "{failure:?}"
    );
    assert!(failure.message.contains("older"), "{failure:?}");
    assert_eq!(daemon.calls().len(), 1);
    assert!(h.display.applied().is_empty());
}
