//! The helper that takes back a trial the editor runs without a daemon when the editor is
//! gone, killed outright included (R-GUI-6, SPEC §7 case 11).
//!
//! A trial in the editor's own process ([`trial`](crate::trial)) holds the
//! [`apply_lock`] from before its recovery until the trial has ended. Before it applies
//! anything it starts this helper, a process of its own (`crabrandr-gui watch-trial`), and
//! waits until the helper says it is [`READY`]; a helper that cannot be started, or that
//! does not get ready, means nothing is applied. The helper leaves the editor's session at
//! once, so that signals for the terminal or the editor's process group do not reach it.
//!
//! The editor holds the write end of the helper's standard input for as long as the trial
//! may need taking back. When the trial has ended (kept, taken back, or a take-back that
//! failed and left nothing to retry) or never started, it writes [`DONE`]: the helper exits
//! and touches nothing. When the input ends without [`DONE`], the editor is gone in the
//! middle; the helper then takes the [`apply_lock`], which the system let go of with the
//! editor, and, if a record of an apply is left, runs the engine's recovery, as the next
//! start would: the trial is taken back. A confirmed trial left no record, and one already
//! taken back neither, so neither is taken back (again). If the helper cannot reach the
//! display, the record stays for the next apply or daemon start.
//!
//! An editor that is stopped (`SIGSTOP`, or `SIGTSTP` from the terminal's Ctrl-Z) holds
//! the lock and the input without ending the trial. So the helper is told how long the
//! trial may take at most: the editor gives a bound when it starts the helper (the
//! longest the trial and the applies around it may take) and, once the trial is on, the
//! time to its deadline plus the longest its take-back may take ([`UNTIL`]); a bound only
//! ever shortens. When the bound has passed with neither [`DONE`] nor the end of the
//! input, the helper kills the editor (`SIGKILL`; one that is stopped dies all the same)
//! and goes on as for an editor that is gone.
//!
//! The editor gives the helper its pid, and the helper kills no other process
//! ([`editor_killer`]): before it says it is ready, it opens a pidfd for that pid and
//! checks that it is the pid of its parent. Through the pidfd the signal cannot reach a
//! process that got the pid after the editor. If either fails, as on a system without
//! pidfds (Linux before 5.3) or for a helper started by hand with another pid, the helper
//! does not get ready, so no trial starts.
//!
//! The lock decides who settles the record. If another process takes it first (a daemon
//! that started meanwhile and waited for it, or an apply), that process runs the recovery
//! before anything else, and the helper, which does not get the lock within [`GRACE`],
//! leaves it to that process.

use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, ChildStdin, Command, ExitCode, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::Context;
use crabrandr::{
    apply_lock,
    client::error_message,
    engine::{Engine, RecordOutcome, RecoveryReport, Settings, SystemClock},
};
use crabrandr_core::{backend::DisplayBackend, lid::LidReading, recovery::ApplyJournal};
use rustix::process::{Pid, PidfdFlags, Signal, getppid, pidfd_open, pidfd_send_signal};

/// The argument of `crabrandr-gui` that starts the helper, followed by the store root, the
/// state directory, the editor's pid and the first bound, in milliseconds
/// ([`Watcher::start`]).
pub const COMMAND: &str = "watch-trial";

/// The helper's process name, so that killing the editor by its name (`pkill
/// crabrandr-gui`) does not kill the helper too. At most 15 bytes, as the system keeps.
pub const PROCESS_NAME: &str = "crabrandr-watch";

/// The start of a line from the editor that gives the helper a new bound, in milliseconds
/// from when it is read, as in `until 2500`.
pub const UNTIL: &str = "until ";

/// The line the helper writes on its standard output once it is ready.
pub const READY: &str = "crabrandr watch-trial: ready";

/// The line the editor writes on the helper's standard input when the trial needs no
/// taking back by the helper.
pub const DONE: &str = "done";

/// How long the editor waits for the helper to get ready.
const READY_WAIT: Duration = Duration::from_secs(10);

/// How long the helper tries to take the lock once the editor is gone. The editor's lock
/// goes with its process at once; a lock still held after this is someone else's.
pub const GRACE: Duration = Duration::from_secs(5);

/// How often the helper tries to take the lock.
const POLL: Duration = Duration::from_millis(20);

/// How a helper that closed its output ended, as ` (exit status: 3)`, if it has within a
/// moment; its own error output went to the editor's.
fn how_it_ended(child: &mut Child) -> String {
    for _ in 0..50 {
        match child.try_wait() {
            Ok(Some(status)) => return format!(" ({status})"),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    " (it closed its output but still runs)".to_owned()
}

/// What to say of a failed `pidfd_send_signal`, if anything: an editor that is gone by now
/// is no failure.
fn kill_failure(result: rustix::io::Result<()>) -> Option<String> {
    match result {
        Err(error) if error != rustix::io::Errno::SRCH => Some(format!(
            "crabrandr-gui {COMMAND}: cannot kill the editor: {error}"
        )),
        _ => None,
    }
}

/// The editor's side: a helper that got ready. Dropped without [`finish`](Self::finish),
/// as unwinding after a panic does, it is left to take the trial back.
pub struct Watcher {
    child: Option<Child>,
    input: Option<ChildStdin>,
}

impl Watcher {
    /// Starts `command`, given this process's pid and `bound` in milliseconds as its last
    /// arguments, as the helper and waits until it is ready. The helper gets a pipe for its input and output, the
    /// editor's error output (for the line that says what it did) and `/` as its
    /// directory.
    pub fn start(mut command: Command, bound: Duration) -> anyhow::Result<Self> {
        let mut child = command
            .arg(std::process::id().to_string())
            .arg(bound.as_millis().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .current_dir("/")
            .spawn()
            .with_context(|| format!("cannot run {:?}", command.get_program()))?;
        let input = child.stdin.take();
        let output = child.stdout.take().expect("its output is a pipe");
        let (said, heard) = mpsc::channel();
        thread::spawn(move || {
            let ready = BufReader::new(output)
                .lines()
                .map_while(Result::ok)
                .any(|line| line == READY);
            let _ = said.send(ready);
        });
        let ready = match heard.recv_timeout(READY_WAIT) {
            Ok(true) => Ok(()),
            Ok(false) => Err(anyhow::anyhow!(
                "it ended before it was ready{}",
                how_it_ended(&mut child)
            )),
            Err(_) => Err(anyhow::anyhow!("it was not ready within {READY_WAIT:?}")),
        };
        let watcher = Self {
            child: Some(child),
            input,
        };
        match ready {
            Ok(()) => Ok(watcher),
            Err(error) => {
                watcher.stop();
                Err(error)
            }
        }
    }

    /// Tells the helper the trial ends within `bound` from now, unless the editor is stuck.
    pub fn until(&mut self, bound: Duration) {
        if let Some(input) = &mut self.input {
            let _ = writeln!(input, "{UNTIL}{}", bound.as_millis()).and_then(|()| input.flush());
        }
    }

    /// Tells the helper that the trial needs no taking back by it; it exits.
    pub fn finish(mut self) {
        if let Some(mut input) = self.input.take() {
            let _ = writeln!(input, "{DONE}").and_then(|()| input.flush());
        }
    }

    /// Ends a helper that is of no use.
    fn stop(mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // Closing the input without `DONE` leaves the trial to the helper.
        self.input = None;
        if let Some(mut child) = self.child.take() {
            // Reaped on the side: the helper may take a while, and must not keep the
            // editor waiting.
            thread::spawn(move || child.wait());
        }
    }
}

/// What the helper did.
#[derive(Debug)]
pub enum Outcome {
    /// The editor said the trial needs nothing from it.
    Done,
    /// Someone else held the lock past [`GRACE`]: they settle the record.
    LeftToHolder,
    /// The lock was free and no record was left: nothing to take back.
    NothingLeft,
    /// The recovery ran on the record left.
    Recovered(RecoveryReport),
    /// The recovery could not run or failed; the record stays where the engine leaves it.
    Failed(String),
}

impl Outcome {
    /// What the helper did, in a line.
    pub fn describe(&self) -> String {
        match self {
            Self::Done => "the editor ended the trial; nothing to do".to_owned(),
            Self::LeftToHolder => "another crabrandr process holds the apply lock; it settles \
                                   the trial"
                .to_owned(),
            Self::NothingLeft | Self::Recovered(RecoveryReport { record: None, .. }) => {
                "no trial was left to take back".to_owned()
            }
            Self::Recovered(RecoveryReport {
                record: Some(record),
                ..
            }) => match record {
                RecordOutcome::Reapplied(Ok(())) => {
                    "took the trial back: the layout from before is applied again".to_owned()
                }
                RecordOutcome::Reapplied(Err(error)) => {
                    format!("could not apply the layout from before again: {error}")
                }
                RecordOutcome::PreviousShown => {
                    "the layout from before is shown; the trial's record is removed".to_owned()
                }
                RecordOutcome::TargetShown => "the trial's layout got through".to_owned(),
                RecordOutcome::Unreadable(why) => {
                    format!("the trial's record could not be read and was removed: {why}")
                }
            },
            Self::Failed(why) => format!("could not take the trial back: {why}"),
        }
    }
}

/// What the helper reaches the display and the lid with, and how it ends an editor that
/// let the bound pass ([`editor_killer`] but in tests).
pub struct Reach<'a> {
    pub connect: &'a dyn Fn() -> anyhow::Result<Box<dyn DisplayBackend>>,
    pub lid: &'a dyn Fn() -> Option<LidReading>,
    pub stop_editor: &'a dyn Fn(),
}

/// Returns what kills the editor, the process `editor` that started the helper. The pidfd
/// is opened here, so that the returned function cannot reach a process that got the pid
/// later. An error when no pidfd can be had, or `editor` is not this process's parent.
pub fn editor_killer(editor: Pid) -> io::Result<impl Fn()> {
    let pidfd = pidfd_open(editor, PidfdFlags::empty())?;
    // Looked at once the pidfd is open: a parent that has this pid now had it then, so
    // the pidfd is the parent's.
    if editor.is_init() || getppid() != Some(editor) {
        return Err(io::Error::other(format!(
            "process {} did not start this helper",
            editor.as_raw_pid()
        )));
    }
    Ok(move || {
        let _ = writeln!(
            io::stderr(),
            "crabrandr-gui {COMMAND}: the editor did not end its trial in time (stopped or \
             stuck); killing it to take the trial back"
        );
        if let Some(failure) = kill_failure(pidfd_send_signal(&pidfd, Signal::KILL)) {
            let _ = writeln!(io::stderr(), "{failure}");
        }
    })
}

/// The helper: see the [module docs](self). Opens the lock file and writes [`READY`] on
/// `ready`, then reads `input` to its end, killing the editor once `bound` (or a shorter
/// one the input gives) has passed; `grace` is [`GRACE`] but in tests.
pub fn run(
    store_root: &Path,
    state_dir: &Path,
    reach: &Reach<'_>,
    input: impl Read + Send + 'static,
    mut ready: impl Write,
    bound: Duration,
    grace: Duration,
) -> io::Result<Outcome> {
    let lock = apply_lock::open(state_dir)?;
    let (line, lines) = mpsc::channel();
    thread::spawn(move || {
        for read in BufReader::new(input).lines() {
            // A read error is the editor gone as much as the end of the input is.
            let Ok(read) = read else { break };
            if line.send(read).is_err() {
                break;
            }
        }
    });
    writeln!(ready, "{READY}")?;
    ready.flush()?;
    drop(ready);
    let mut stop_at = Some(Instant::now() + bound);
    loop {
        let read = match stop_at {
            Some(at) => lines.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => lines.recv().map_err(mpsc::RecvTimeoutError::from),
        };
        match read {
            Ok(line) if line == DONE => return Ok(Outcome::Done),
            Ok(line) => {
                let shorter = line
                    .strip_prefix(UNTIL)
                    .and_then(|millis| millis.parse().ok())
                    .map(|millis| Instant::now() + Duration::from_millis(millis));
                if let (Some(at), Some(shorter)) = (stop_at, shorter) {
                    stop_at = Some(at.min(shorter));
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Stuck, or stopped: its input ends when it is gone.
                (reach.stop_editor)();
                stop_at = None;
            }
        }
    }
    let until = Instant::now() + grace;
    while !apply_lock::try_lock(&lock)? {
        if Instant::now() >= until {
            return Ok(Outcome::LeftToHolder);
        }
        thread::sleep(POLL);
    }
    if matches!(ApplyJournal::new(state_dir).read(), Ok(None)) {
        return Ok(Outcome::NothingLeft);
    }
    let mut backend = match (reach.connect)() {
        Ok(backend) => backend,
        Err(error) => return Ok(Outcome::Failed(format!("{error:#}"))),
    };
    let mut engine = Engine::new(
        store_root,
        state_dir,
        Settings::default(),
        Box::new(SystemClock),
    );
    Ok(match engine.recover(backend.as_mut(), (reach.lid)()) {
        Ok(report) => Outcome::Recovered(report),
        Err(error) => Outcome::Failed(error_message(&error)),
    })
}

/// `crabrandr-gui watch-trial STORE_ROOT STATE_DIR EDITOR_PID BOUND_MS`: takes its own
/// process name and leaves the caller's session, then [`run`]s on standard input and
/// output, with `connect` and `lid` as in [`Reach`], and says what it did in a line on its
/// error output. The exit code says whether the helper could watch and the recovery, if one
/// ran, succeeded; nobody reads it once the editor is gone.
pub fn main(
    args: &[OsString],
    connect: &dyn Fn() -> anyhow::Result<Box<dyn DisplayBackend>>,
    lid: &dyn Fn() -> Option<LidReading>,
) -> ExitCode {
    let [store_root, state_dir, editor, bound] = args else {
        return ExitCode::from(2);
    };
    let editor = editor
        .to_str()
        .and_then(|pid| pid.parse().ok())
        .filter(|pid| *pid > 0)
        .and_then(Pid::from_raw);
    let bound = bound.to_str().and_then(|bound| bound.parse().ok());
    let (Some(editor), Some(bound)) = (editor, bound) else {
        return ExitCode::from(2);
    };
    let _ = rustix::thread::set_name(&std::ffi::CString::new(PROCESS_NAME).expect("no NUL"));
    // Not in the terminal's or the editor's process group any more: what ends them does
    // not end the helper. It is no group leader yet, as a fresh child.
    let _ = rustix::process::setsid();
    let outcome = editor_killer(editor).and_then(|stop_editor| {
        run(
            Path::new(store_root),
            Path::new(state_dir),
            &Reach {
                connect,
                lid,
                stop_editor: &stop_editor,
            },
            io::stdin(),
            io::stdout().lock(),
            Duration::from_millis(bound),
            GRACE,
        )
    });
    let said = match &outcome {
        Ok(outcome) => outcome.describe(),
        Err(error) => format!("could not watch the trial: {error}"),
    };
    // Its terminal may be gone: nothing to do about a line that cannot be written.
    let _ = writeln!(io::stderr(), "crabrandr-gui {COMMAND}: {said}");
    match outcome {
        Ok(Outcome::Failed(_)) | Err(_) => ExitCode::FAILURE,
        Ok(_) => ExitCode::SUCCESS,
    }
}

#[cfg(test)]
pub(crate) mod tests;
