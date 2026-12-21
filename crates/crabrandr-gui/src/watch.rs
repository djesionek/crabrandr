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
//! The lock decides who settles the record. If another process takes it first (a daemon
//! that started meanwhile and waited for it, or an apply), that process runs the recovery
//! before anything else, and the helper, which does not get the lock within [`GRACE`],
//! leaves it to that process.

use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Write},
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
    engine::{Engine, RecoveryReport, Settings, SystemClock},
};
use crabrandr_core::{backend::DisplayBackend, lid::LidReading, recovery::ApplyJournal};

/// The argument of `crabrandr-gui` that starts the helper, followed by the store root and
/// the state directory.
pub const COMMAND: &str = "watch-trial";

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

/// The editor's side: a helper that got ready. Dropped without [`finish`](Self::finish),
/// as unwinding after a panic does, it is left to take the trial back.
pub struct Watcher {
    child: Option<Child>,
    input: Option<ChildStdin>,
}

impl Watcher {
    /// Starts `command` as the helper and waits until it is ready. The helper gets a pipe
    /// for its input and output, no error output (it has no terminal to write to) and `/`
    /// as its directory.
    pub fn start(mut command: Command) -> anyhow::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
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
            Ok(false) => Err(anyhow::anyhow!("it ended before it was ready")),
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

/// What the helper reaches the display and the lid with.
pub struct Reach<'a> {
    pub connect: &'a dyn Fn() -> anyhow::Result<Box<dyn DisplayBackend>>,
    pub lid: &'a dyn Fn() -> Option<LidReading>,
}

/// The helper: see the [module docs](self). Opens the lock file and writes [`READY`] on
/// `ready`, then reads `input` to its end; `grace` is [`GRACE`] but in tests.
pub fn run(
    store_root: &Path,
    state_dir: &Path,
    reach: &Reach<'_>,
    input: impl BufRead,
    mut ready: impl Write,
    grace: Duration,
) -> io::Result<Outcome> {
    let lock = apply_lock::open(state_dir)?;
    writeln!(ready, "{READY}")?;
    ready.flush()?;
    drop(ready);
    for line in input.lines() {
        // A read error is the editor gone as much as the end of the input is.
        match line {
            Ok(line) if line == DONE => return Ok(Outcome::Done),
            Ok(_) => {}
            Err(_) => break,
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

/// `crabrandr-gui watch-trial STORE_ROOT STATE_DIR`: leaves the caller's session, then
/// [`run`]s on standard input and output. The exit code says whether the recovery, if one
/// ran, failed; nobody reads it, as the editor may be gone.
pub fn main(args: &[OsString], reach: &Reach<'_>) -> ExitCode {
    let [store_root, state_dir] = args else {
        return ExitCode::from(2);
    };
    // Not in the terminal's or the editor's process group any more: what ends them does
    // not end the helper. It is no group leader yet, as a fresh child.
    let _ = rustix::process::setsid();
    let outcome = run(
        Path::new(store_root),
        Path::new(state_dir),
        reach,
        io::stdin().lock(),
        io::stdout().lock(),
        GRACE,
    );
    match outcome {
        Ok(Outcome::Failed(_)) | Err(_) => ExitCode::FAILURE,
        Ok(_) => ExitCode::SUCCESS,
    }
}

#[cfg(test)]
pub(crate) mod tests;
