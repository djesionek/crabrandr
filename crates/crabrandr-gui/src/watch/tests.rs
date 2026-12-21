//! The helper on a fake display, in this process: its input stands for the editor.

use std::{fs, io::Cursor, path::PathBuf};

use crabrandr::engine::{ApplyRequest, Engine};
use crabrandr_core::model::ConnectorName;

use super::*;
use crate::session::tests::{Harness, TempDir, harness, moved};

/// Longest a test waits for a helper process. Only a hang guard.
const HANG: Duration = Duration::from_secs(30);

fn engine(h: &Harness) -> Engine {
    Engine::new(
        &h.session.store_root,
        &h.session.state_dir,
        Settings::default(),
        Box::new(SystemClock),
    )
}

/// Starts a trial that moves `DP-1` to x = 100, as the editor does, and returns the engine
/// that runs it.
fn trial(h: &Harness) -> Engine {
    let mut engine = engine(h);
    let request = ApplyRequest {
        source: moved(),
        save: true,
        lid: None,
    };
    engine
        .trial_apply_for(&mut h.display.backend(), &request, Duration::from_secs(15))
        .unwrap();
    assert_eq!(shown_at(h), 100);
    engine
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

fn record_left(h: &Harness) -> bool {
    ApplyJournal::new(&h.session.state_dir).path().exists()
}

/// Runs the helper on `h`'s display with `input` from the editor; returns what it did and
/// what it wrote.
fn watch(h: &Harness, input: &str, grace: Duration) -> (Outcome, String) {
    let display = h.display.clone();
    let connect = move || Ok(Box::new(display.backend()) as Box<dyn DisplayBackend>);
    watch_with(h, &connect, input, grace)
}

fn watch_with(
    h: &Harness,
    connect: &dyn Fn() -> anyhow::Result<Box<dyn DisplayBackend>>,
    input: &str,
    grace: Duration,
) -> (Outcome, String) {
    let mut said = Vec::new();
    let reach = Reach {
        connect,
        lid: &|| None,
    };
    let outcome = run(
        &h.session.store_root,
        &h.session.state_dir,
        &reach,
        Cursor::new(input.as_bytes()),
        &mut said,
        grace,
    )
    .unwrap();
    (outcome, String::from_utf8(said).unwrap())
}

fn unreachable() -> anyhow::Result<Box<dyn DisplayBackend>> {
    panic!("the helper was not to reach the display")
}

#[test]
fn once_the_editor_is_gone_the_trial_is_taken_back() {
    let h = harness();
    drop(trial(&h));
    let (outcome, said) = watch(&h, "", GRACE);
    assert_eq!(said, format!("{READY}\n"));
    assert!(matches!(outcome, Outcome::Recovered(_)), "{outcome:?}");
    assert_eq!(shown_at(&h), 0);
    assert!(!record_left(&h));
}

#[test]
fn told_done_the_helper_touches_nothing() {
    let h = harness();
    // Even with a record left: the editor took care of it, or leaves it for later.
    drop(trial(&h));
    let (outcome, said) = watch_with(&h, &unreachable, "done\n", GRACE);
    assert_eq!(said, format!("{READY}\n"));
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    assert_eq!(shown_at(&h), 100);
    assert!(record_left(&h));
}

#[test]
fn a_confirmed_trial_is_not_taken_back() {
    let h = harness();
    let mut engine = trial(&h);
    engine.confirm(&mut h.display.backend(), None).unwrap();
    let (outcome, _) = watch_with(&h, &unreachable, "", GRACE);
    assert!(matches!(outcome, Outcome::NothingLeft), "{outcome:?}");
    assert_eq!(shown_at(&h), 100);
}

#[test]
fn a_trial_taken_back_already_is_not_taken_back_again() {
    let h = harness();
    let mut engine = trial(&h);
    engine.revert(&mut h.display.backend(), None).unwrap();
    let applied = h.display.applied().len();
    let (outcome, _) = watch_with(&h, &unreachable, "", GRACE);
    assert!(matches!(outcome, Outcome::NothingLeft), "{outcome:?}");
    assert_eq!(h.display.applied().len(), applied);
}

#[test]
fn while_someone_else_holds_the_lock_the_trial_is_theirs_to_settle() {
    let h = harness();
    drop(trial(&h));
    // A daemon that started, say: it recovers once it has the lock.
    let lock = apply_lock::try_take(&h.session.state_dir).unwrap().unwrap();
    let (outcome, _) = watch_with(&h, &unreachable, "", Duration::from_millis(200));
    assert!(matches!(outcome, Outcome::LeftToHolder), "{outcome:?}");
    assert_eq!(shown_at(&h), 100);
    assert!(record_left(&h));
    drop(lock);
}

#[test]
fn the_lock_of_an_editor_on_its_way_out_is_waited_for() {
    let h = harness();
    drop(trial(&h));
    let lock = apply_lock::try_take(&h.session.state_dir).unwrap().unwrap();
    let going = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(lock);
    });
    let (outcome, _) = watch(&h, "", GRACE);
    going.join().unwrap();
    assert!(matches!(outcome, Outcome::Recovered(_)), "{outcome:?}");
    assert_eq!(shown_at(&h), 0);
}

#[test]
fn a_display_out_of_reach_leaves_the_record_for_the_next_start() {
    let h = harness();
    drop(trial(&h));
    let connect = || anyhow::bail!("no display");
    let (outcome, _) = watch_with(&h, &connect, "", GRACE);
    assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
    assert!(record_left(&h));
    // The lock went with the helper: the next apply takes the trial back.
    let mut engine = engine(&h);
    engine.recover(&mut h.display.backend(), None).unwrap();
    assert_eq!(shown_at(&h), 0);
}

/// A helper that writes what it reads to `heard`, then `end` once its input has ended.
pub(crate) fn recording(heard: &std::path::Path) -> Command {
    let mut command = Command::new("sh");
    command.args([
        "-c",
        &format!(
            "echo '{READY}' && cat > '{0}' && echo end >> '{0}'",
            heard.display()
        ),
    ]);
    command
}

pub(crate) fn wait_for_end(heard: &std::path::Path) -> String {
    let until = Instant::now() + HANG;
    loop {
        let text = fs::read_to_string(heard).unwrap_or_default();
        if text.ends_with("end\n") {
            return text;
        }
        assert!(Instant::now() < until, "the helper did not end: {text:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn heard_file(dir: &TempDir) -> PathBuf {
    dir.path().join("heard")
}

#[test]
fn a_helper_told_done_reads_done() {
    let dir = TempDir::new();
    let heard = heard_file(&dir);
    Watcher::start(recording(&heard)).unwrap().finish();
    assert_eq!(wait_for_end(&heard), "done\nend\n");
}

#[test]
fn a_helper_dropped_unfinished_reads_only_the_end_of_its_input() {
    let dir = TempDir::new();
    let heard = heard_file(&dir);
    drop(Watcher::start(recording(&heard)).unwrap());
    assert_eq!(wait_for_end(&heard), "end\n");
}

#[test]
fn a_helper_that_cannot_run_or_never_gets_ready_is_an_error() {
    let missing = Watcher::start(Command::new("/nonexistent/crabrandr-helper"));
    assert!(missing.is_err());
    let mut quits = Command::new("sh");
    quits.args(["-c", "echo not ready"]);
    let error = Watcher::start(quits).err().unwrap();
    assert!(error.to_string().contains("before it was ready"), "{error}");
}
