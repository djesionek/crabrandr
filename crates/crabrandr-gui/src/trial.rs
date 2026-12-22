//! Trial applies (R-GUI-3): the editor's layout goes on screen unsaved and is taken back
//! unless the user keeps it in time. It is the editor's only way to change the screen.
//!
//! [`start`] does all of it on a thread of its own and reports through a stream of
//! [`Update`]s: first whether the setup is still the one the editor shows, then whether the
//! trial started, then how it ended. A started trial is kept or taken back through its
//! [`Control`].
//!
//! # Through the daemon (R-DMN-7)
//!
//! When a daemon runs, it runs the trial: `trial_apply` with the configured
//! `confirm_timeout_s`, then `confirm` or `revert`. The countdown shown is the timeout the
//! daemon answered, at most [`MAX_TIMEOUT_SECS`]. How the trial ended is what the daemon's
//! `trial_ended` event says, read on a second, subscribed connection opened before the
//! trial starts; nothing is concluded from the time alone. Should the window be killed, the
//! daemon takes the trial back when its time is up.
//!
//! # In this process (R-GUI-6)
//!
//! Without a daemon the engine runs the trial on the thread [`start`] made, which also
//! keeps the deadline: the layout is taken back when the time is up even if the window
//! hangs. Dropping the last [`Control`], as unwinding after a panic does, takes the trial
//! back and waits for that. The trial holds the [`apply_lock`] from before the engine's
//! recovery until it has ended, so no other apply, no daemon that starts meanwhile and no
//! second editor takes it back behind its back; while another process holds the lock, no
//! trial starts. For a process killed outright, a helper process ([`watch`](crate::watch))
//! is started before anything is applied, and nothing is applied if it cannot be: once
//! the process is gone it takes the trial back, the window says so while the trial runs
//! ([`NO_DAEMON_NOTE`]). The helper is told how long the trial may take at most
//! ([`helper_bound`], then the time left once it runs); a process stopped or stuck past
//! that is killed by the helper, which then takes the trial back all the same. If the helper cannot reach the display, the engine's record of
//! the trial stays and the next apply or daemon start takes it back (SPEC §7 case 11), as
//! after a take-back that loses the connection to the display ([`Ended::RevertPending`]).
//! A take-back that fails is judged as the daemon judges it: when the recovery the engine
//! runs after a failed rollback brings the layout from before back and leaves an output
//! lit, the trial was taken back, with a warning, also when its rescue had to switch that
//! output on. When the rollback failed and the recovery did not do that, or when after
//! another failure a dark screen had to be lit, the screen is not known for sure, and it
//! is said whether the trial's record stays ([`Ended::RevertUnsure`]). Otherwise the
//! trial's layout is still shown ([`Ended::RevertFailed`]).
//! A panic on the trial's thread ends the stream with [`Ended::Lost`].

use std::{
    panic::{self, AssertUnwindSafe},
    path::Path,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use crabrandr::{
    apply_lock,
    client::{self, Client, Refused, Route, error_message, recovery_notes},
    engine::{
        ApplyRequest, Engine, EngineError, LayoutSource, RecordOutcome, RecordProblem,
        RecoveryReport, RevertReason, SystemClock, TrialEnd,
    },
    protocol::{
        ApplyFailure, ErrorCode, Event, ExpectedMonitor, PAUSE_WAIT, Rollback, TrialOutcome,
    },
};
use crabrandr_core::{
    backend::{ApplyError, BackendError},
    model::Layout,
    recovery::{ApplyJournal, JournalError},
};
use iced::futures::{Stream, channel::mpsc as stream};

use crate::{
    editor::{self, Monitor},
    session::Session,
    watch::Watcher,
};

/// The longest countdown shown: no trial waits longer (R-DMN-7).
pub const MAX_TIMEOUT_SECS: u32 = 180;

/// How long the connection that follows a trial waits for the daemon's next event. A
/// revert may stay pending while the display cannot be reached, so this is long.
const WATCH_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// What a request is answered with once the trial in this process has ended. How it ended
/// follows as [`Update::Ended`].
pub const ALREADY_ENDED: &str = "the trial has already ended";

/// Why a trial ended as [`Ended::Lost`] when its thread panicked.
const STOPPED: &str = "the trial stopped unexpectedly";

/// Said when the daemon's events stop during a trial: what a daemon that stopped did with
/// it (R-DMN-8, SPEC §7 case 11).
const DAEMON_GONE: &str = "if the daemon stopped, it takes back a trial that was not kept, \
                           before it exits or else at its next start";

/// Shown while a trial runs in this process (R-GUI-6).
pub const NO_DAEMON_NOTE: &str = "No daemon runs: if this window is killed, a helper takes \
                                  the layout back (or, if it cannot reach the display, the \
                                  next crabrandr run does).";

/// Why something was not done, as the dialog shows it (R-Q-6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    /// Where an apply failed (R-X11-3), when it was one.
    pub detail: Option<ApplyFailure>,
    /// What the screen shows now, when the end of the trial says it instead of the
    /// rollback: after a take-back that failed, "the layout from before" would be the
    /// layout on trial.
    pub screen: Option<String>,
}

impl Failure {
    pub fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            detail: None,
            screen: None,
        }
    }

    /// An error of the client: the daemon's refusal with its message and, for
    /// `apply_failed`, where the apply failed.
    fn of_client(error: &anyhow::Error) -> Self {
        match error.downcast_ref::<Refused>() {
            Some(Refused(body)) => Self {
                message: body.message.clone(),
                detail: body.apply_failure(),
                screen: None,
            },
            None => Self::plain(format!("{error:#}")),
        }
    }

    /// An error of the engine in this process, read as the daemon reads it.
    fn of_engine(error: &EngineError) -> Self {
        let detail = match error {
            EngineError::Source(_)
            | EngineError::Query(_)
            | EngineError::Setup(_)
            | EngineError::Resolve(_) => Some(ApplyFailure::REFUSED),
            EngineError::Apply { error, .. } => Some(ApplyFailure::from(error)),
            _ => None,
        };
        Self {
            message: error_message(error),
            detail,
            screen: None,
        }
    }

    /// The lines of the dialog: the message, then for an apply the output, the step and
    /// what the screen shows now.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.message.clone()];
        if let Some(detail) = &self.detail {
            // Only a layout refused before anything changed failed before the first step;
            // after a lost connection where it failed is not known.
            let refused = detail.rollback == Rollback::NotNeeded;
            lines.push(match &detail.output {
                Some(output) => format!("Output: {output}"),
                None if refused => {
                    "Output: none, the failure belongs to no single output".to_owned()
                }
                None => "Output: unknown".to_owned(),
            });
            lines.push(match &detail.step {
                Some(step) => format!("Step: {step}"),
                None if refused => {
                    "Step: none, the layout was refused before the first step".to_owned()
                }
                None => "Step: unknown".to_owned(),
            });
            // What the screen shows is said below when the end of the trial says it.
            if self.screen.is_none() {
                lines.push(
                    match detail.rollback {
                        Rollback::NotNeeded => "Nothing was changed.",
                        Rollback::Succeeded => "The layout from before is back.",
                        Rollback::Failed => {
                            "Restoring the layout from before failed too: the layout may be \
                         partly applied."
                        }
                        Rollback::Unknown => {
                            "The connection to the display was lost: what the screen shows is \
                         unknown."
                        }
                    }
                    .to_owned(),
                );
            }
        }
        lines.extend(self.screen.clone());
        lines
    }
}

/// How a trial ended. Only what the daemon or the engine said: never a guess from the
/// clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// Kept: the layout stays.
    Confirmed,
    /// Taken back on request: the layout from before is back. Problems that did not stop
    /// that, one line each.
    Reverted(Vec<String>),
    /// Not kept in time: the layout from before is back. Problems that did not stop that,
    /// one line each.
    TimedOut(Vec<String>),
    /// It was to be taken back, but its layout is still shown, unsaved; why.
    RevertFailed(String),
    /// In this process: the connection to the display was lost while the layout was being
    /// taken back, so what the screen shows is unknown; why. The engine's record of the
    /// trial stays, and the next apply in this process or the next daemon start takes it
    /// back (SPEC §7 case 11).
    RevertPending(String),
    /// In this process: taking the layout back failed, and what came after it (a recovery
    /// that failed, a dark screen lit) leaves the screen not known for sure; why, and
    /// what is left of the trial's record.
    RevertUnsure(String, Record),
    /// The daemon ended the trial with an outcome this build does not know.
    Unknown,
    /// The trial could not be followed to its end: the connection that followed it
    /// failed, or the thread that ran it stopped; why.
    Lost(String),
}

/// What is left of a trial's record, which the next recovery goes by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record {
    /// It is there: the next apply or daemon start tries to take the trial back.
    Stays,
    /// There is none, or none that can be used: nothing takes the trial back later.
    Gone,
    /// It cannot be read now.
    Unknown,
}

fn record_left(state_dir: &Path) -> Record {
    match ApplyJournal::new(state_dir).read() {
        Ok(Some(_)) => Record::Stays,
        Ok(None) | Err(JournalError::Invalid(_)) => Record::Gone,
        Err(JournalError::Io { .. }) => Record::Unknown,
    }
}

/// What [`start`] reports, in this order: [`Update::SetupChanged`] or [`Update::Refused`]
/// alone, or [`Update::Started`] and later [`Update::Ended`].
#[derive(Debug, Clone)]
pub enum Update {
    /// The monitors connected now are not those the editor was given: nothing was applied.
    /// These are the monitors now.
    SetupChanged(Vec<Monitor>),
    /// No trial started, and nothing changed except as the failure says.
    Refused(Failure),
    Started {
        control: Arc<Control>,
        /// When the layout is taken back unless kept.
        deadline: Instant,
        /// The countdown in seconds, at most [`MAX_TIMEOUT_SECS`].
        timeout_secs: u32,
        /// Problems that did not stop the trial, one line each.
        warnings: Vec<String>,
    },
    Ended(Ended),
}

/// The answer to [`Control::confirm`] or [`Control::revert`]: warnings that did not make it
/// fail, or why it failed. How the trial ended comes as [`Update::Ended`] either way.
pub type Answer = Result<Vec<String>, Failure>;

/// Keeps or takes back a running trial.
pub struct Control {
    way: Way,
}

enum Way {
    Daemon(std::sync::Mutex<Client>),
    Direct(Worker),
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let way = match self.way {
            Way::Daemon(_) => "daemon",
            Way::Direct(_) => "in process",
        };
        f.debug_struct("Control").field("way", &way).finish()
    }
}

impl Control {
    /// Keeps the layout. Too late once the time is up: the trial is taken back instead.
    /// Blocks.
    pub fn confirm(&self) -> Answer {
        match &self.way {
            Way::Daemon(client) => lock(client)
                .confirm()
                .map(|result| result.warnings)
                .map_err(|error| Failure::of_client(&error)),
            Way::Direct(worker) => worker.ask(Command::Confirm),
        }
    }

    /// Takes the layout back now. Blocks.
    pub fn revert(&self) -> Answer {
        match &self.way {
            Way::Daemon(client) => lock(client)
                .revert()
                .map(|result| result.warnings)
                .map_err(|error| Failure::of_client(&error)),
            Way::Direct(worker) => worker.ask(Command::Revert),
        }
    }
}

#[cfg(test)]
impl Control {
    /// A control whose trial has ended: it asks nothing of anyone.
    pub(crate) fn ended() -> Arc<Self> {
        let (commands, _) = mpsc::channel();
        let (_, done) = mpsc::channel();
        Arc::new(Self {
            way: Way::Direct(Worker {
                commands: Some(commands),
                done: std::sync::Mutex::new(done),
            }),
        })
    }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The thread that runs a trial in this process.
struct Worker {
    commands: Option<mpsc::Sender<Command>>,
    /// Closed by the worker when it is done. In a mutex only to be shared.
    done: std::sync::Mutex<mpsc::Receiver<()>>,
}

enum Command {
    Confirm(mpsc::Sender<Answer>),
    Revert(mpsc::Sender<Answer>),
}

impl Worker {
    fn ask(&self, command: fn(mpsc::Sender<Answer>) -> Command) -> Answer {
        let over = || Failure::plain(ALREADY_ENDED);
        let (reply, answer) = mpsc::channel();
        match &self.commands {
            Some(commands) if commands.send(command(reply)).is_ok() => {
                answer.recv().unwrap_or_else(|_| Err(over()))
            }
            _ => Err(over()),
        }
    }
}

impl Drop for Worker {
    /// Takes a running trial back and waits until the worker is done: the screen must not
    /// keep a layout nobody can keep any more.
    fn drop(&mut self) {
        self.commands = None;
        let done = self
            .done
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = done.recv();
    }
}

/// The confirmation timeout to ask for: the configured one, within 1 to
/// [`MAX_TIMEOUT_SECS`] seconds.
fn requested_timeout(session: &Session) -> u32 {
    let secs = session.settings.confirm_timeout.as_secs();
    u32::try_from(secs)
        .unwrap_or(u32::MAX)
        .clamp(1, MAX_TIMEOUT_SECS)
}

/// Whether the monitors connected now differ from `seen` in anything but their settings:
/// another monitor, connector, mode list or capability.
pub fn setup_changed(seen: &[Monitor], now: &[Monitor]) -> bool {
    let setup = |monitors: &[Monitor]| -> Vec<_> {
        monitors
            .iter()
            .map(|m| {
                (
                    m.connector.clone(),
                    m.monitor.clone(),
                    m.modes.clone(),
                    m.preferred_mode,
                    m.capabilities.clone(),
                )
            })
            .collect()
    };
    setup(seen) != setup(now)
}

type Out = stream::UnboundedSender<Update>;

/// Starts a trial of `layout`, made in an editor that shows `seen`, on a thread of its own;
/// see the [module docs](self). The monitors are read again first: if the setup changed
/// since `seen` was read, nothing is applied.
pub fn start(
    session: Arc<Session>,
    seen: Vec<Monitor>,
    layout: Layout,
) -> impl Stream<Item = Update> + Send + 'static {
    start_source(session, seen, LayoutSource::Layout(layout))
}

/// [`start`] for a layout from anywhere, such as a saved profile: confirming the trial of
/// one remembers it as the setup's profile and does not rewrite it (R-PROF-9).
pub fn start_source(
    session: Arc<Session>,
    seen: Vec<Monitor>,
    source: LayoutSource,
) -> impl Stream<Item = Update> + Send + 'static {
    let (out, updates) = stream::unbounded();
    thread::spawn(move || {
        // A panic here must still end the trial for the window, or it waits for ever.
        let ran = panic::catch_unwind(AssertUnwindSafe(|| run(&session, &seen, source, &out)));
        if ran.is_err() {
            send(&out, Update::Ended(Ended::Lost(STOPPED.to_owned())));
        }
    });
    updates
}

fn send(out: &Out, update: Update) {
    // A window that stopped listening has closed; a running trial is still taken back.
    let _ = out.unbounded_send(update);
}

fn run(session: &Session, seen: &[Monitor], source: LayoutSource, out: &Out) {
    let refused = |failure| send(out, Update::Refused(failure));
    let now = match editor::read(session) {
        Ok(now) => now,
        Err(error) => {
            return refused(Failure::plain(format!(
                "cannot read the monitors again before applying: {error:#}; nothing was applied"
            )));
        }
    };
    if setup_changed(seen, &now) {
        return send(out, Update::SetupChanged(now));
    }
    let timeout_secs = requested_timeout(session);
    match client::route(session.socket.as_deref()) {
        Ok(Route::Daemon(requests)) => {
            through_daemon(session, requests, source, seen, timeout_secs, out);
        }
        Ok(Route::Direct) => in_process(session, source, seen, timeout_secs, out),
        Err(error) => refused(Failure::plain(format!("{error:#}"))),
    }
}

/// The monitors of `seen`, each on its connector: what the daemon or the engine checks
/// right before the apply, after any `pre_apply` hook (R-GUI-8).
pub(crate) fn expected(seen: &[Monitor]) -> Vec<ExpectedMonitor> {
    let mut expect: Vec<ExpectedMonitor> = seen
        .iter()
        .map(|m| ExpectedMonitor {
            monitor: m.monitor.clone(),
            connector: m.connector.clone(),
        })
        .collect();
    expect.sort();
    expect
}

/// The daemon or the engine found other monitors than those the layout was made for, and
/// applied nothing: they are read again, for the editor to show.
fn changed_meanwhile(session: &Session, out: &Out) {
    match editor::read(session) {
        Ok(now) => send(out, Update::SetupChanged(now)),
        Err(error) => send(
            out,
            Update::Refused(Failure::plain(format!(
                "the connected monitors changed right before the apply, so nothing was \
                 applied, and they cannot be read again: {error:#}"
            ))),
        ),
    }
}

/// A second connection to the daemon that receives its events.
fn follow(session: &Session) -> anyhow::Result<Client> {
    let socket = session.socket.as_deref().expect("a daemon was found there");
    let mut watcher =
        Client::connect(socket)?.ok_or_else(|| anyhow::anyhow!("the daemon has stopped"))?;
    watcher.hello()?;
    watcher.subscribe()?;
    watcher.set_timeout(WATCH_TIMEOUT)?;
    Ok(watcher)
}

fn through_daemon(
    session: &Session,
    mut requests: Client,
    source: LayoutSource,
    seen: &[Monitor],
    timeout_secs: u32,
    out: &Out,
) {
    let target = match client::target_for(&session.store_root, &source) {
        Ok(target) => target,
        Err(error) => {
            return send(out, Update::Refused(Failure::plain(format!("{error:#}"))));
        }
    };
    // Subscribed before the trial starts, so that its end cannot be missed.
    let mut watcher = match follow(session) {
        Ok(watcher) => watcher,
        Err(error) => {
            return send(
                out,
                Update::Refused(Failure::plain(format!(
                    "cannot follow a trial on the daemon: {error:#}; nothing was applied"
                ))),
            );
        }
    };
    requests.set_hook_wait(client::hook_wait(&session.hooks, &session.store_root));
    let answered = match requests.trial_apply_expecting(target, timeout_secs, Some(expected(seen)))
    {
        Ok(answer) => answer,
        Err(error) => {
            return match error.downcast_ref::<Refused>().map(|r| r.0.code) {
                Some(ErrorCode::SetupChanged) => changed_meanwhile(session, out),
                Some(ErrorCode::InvalidParams) => send(
                    out,
                    Update::Refused(Failure::plain(format!(
                        "{}; nothing was applied. The daemon may be older than this window, \
                         and cannot check the monitors right before the apply: restart it",
                        Failure::of_client(&error).message
                    ))),
                ),
                _ => send(out, Update::Refused(Failure::of_client(&error))),
            };
        }
    };
    let timeout_secs = answered.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);
    send(
        out,
        Update::Started {
            control: Arc::new(Control {
                way: Way::Daemon(std::sync::Mutex::new(requests)),
            }),
            deadline: Instant::now() + Duration::from_secs(timeout_secs.into()),
            timeout_secs,
            warnings: answered.panel_modes,
        },
    );
    send(out, Update::Ended(wait_for_end(&mut watcher)));
}

/// How the trial ended, as the daemon's `trial_ended` says: the first after the trial's
/// `trial_started`, so that the end of an earlier trial is not taken for it.
fn wait_for_end(watcher: &mut Client) -> Ended {
    let mut started = false;
    loop {
        match watcher.next_event() {
            Ok(Event::TrialStarted { .. }) => started = true,
            Ok(Event::TrialEnded { outcome, message }) if started => {
                return match outcome {
                    TrialOutcome::Confirmed => Ended::Confirmed,
                    TrialOutcome::Reverted => Ended::Reverted(Vec::new()),
                    TrialOutcome::TimedOut => Ended::TimedOut(Vec::new()),
                    TrialOutcome::RevertFailed => Ended::RevertFailed(
                        message.unwrap_or_else(|| "the daemon did not say why".to_owned()),
                    ),
                    TrialOutcome::Unknown => Ended::Unknown,
                };
            }
            Ok(_) => {}
            Err(error) => return Ended::Lost(format!("{error:#}; {DAEMON_GONE}")),
        }
    }
}

/// What keeps a trial in this process safe from others and from the end of this process:
/// the [`apply_lock`] and the helper. [`Guard::done`] when the trial needs no taking back
/// by the helper; dropped otherwise, as when unwinding after a panic, it leaves the trial
/// to the helper.
struct Guard {
    watcher: Option<Watcher>,
    _lock: std::fs::File,
}

impl Guard {
    /// Takes the lock and starts the helper, which kills this process should a trial of
    /// `timeout` not end within [`helper_bound`]; `None`, after saying why, when either
    /// fails: nothing may be applied then.
    fn take(session: &Session, timeout: Duration, out: &Out) -> Option<Self> {
        let refused = |message: String| {
            send(
                out,
                Update::Refused(Failure::plain(format!("{message}; nothing was applied"))),
            );
        };
        let lock = match apply_lock::try_take(&session.state_dir) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                refused(apply_lock::BUSY.to_owned());
                return None;
            }
            Err(error) => {
                refused(format!(
                    "cannot take the lock {}: {error}",
                    apply_lock::path(&session.state_dir).display()
                ));
                return None;
            }
        };
        match (session.watcher)()
            .map_err(anyhow::Error::from)
            .and_then(|command| Watcher::start(command, helper_bound(session, timeout)))
        {
            Ok(watcher) => Some(Self {
                watcher: Some(watcher),
                _lock: lock,
            }),
            Err(error) => {
                refused(format!(
                    "cannot start the helper that takes the trial back should this window be \
                     killed: {error:#}"
                ));
                None
            }
        }
    }

    /// The trial runs until `deadline`: the helper is told to wait no longer than that and
    /// a take-back.
    fn until(&mut self, session: &Session, deadline: Instant) {
        if let Some(watcher) = &mut self.watcher {
            let left = deadline.saturating_duration_since(Instant::now());
            watcher.until(left.saturating_add(longest_apply(session)));
        }
    }

    /// The trial has ended, or never started: the helper exits, the lock is let go.
    fn done(mut self) {
        if let Some(watcher) = self.watcher.take() {
            watcher.finish();
        }
    }
}

/// The longest one apply of the engine may take: its hooks ([`client::hook_wait`]) and
/// [`PAUSE_WAIT`] for the rest, as a client allows for an apply of the daemon.
fn longest_apply(session: &Session) -> Duration {
    client::hook_wait(&session.hooks, &session.store_root).saturating_add(PAUSE_WAIT)
}

/// How long the helper waits for a trial of `timeout` to end before it takes this process
/// for stuck or stopped and kills it (R-GUI-6): the trial and the three applies around it
/// (the recovery before, the trial's own and its take-back).
pub(crate) fn helper_bound(session: &Session, timeout: Duration) -> Duration {
    timeout.saturating_add(longest_apply(session).saturating_mul(3))
}

fn in_process(
    session: &Session,
    source: LayoutSource,
    seen: &[Monitor],
    timeout_secs: u32,
    out: &Out,
) {
    let timeout = Duration::from_secs(timeout_secs.into());
    let mut guard = Guard::take(session, timeout, out);
    if guard.is_none() {
        return;
    }
    in_process_guarded(session, source, seen, timeout_secs, out, &mut guard);
    // Whatever returned, the trial needs no taking back by the helper: it never started, or
    // it has ended.
    if let Some(guard) = guard {
        guard.done();
    }
}

fn in_process_guarded(
    session: &Session,
    source: LayoutSource,
    seen: &[Monitor],
    timeout_secs: u32,
    out: &Out,
    guard: &mut Option<Guard>,
) {
    let refused = |failure| send(out, Update::Refused(failure));
    let mut backend = match (session.connect)() {
        Ok(backend) => backend,
        Err(error) => return refused(Failure::plain(format!("{error:#}"))),
    };
    let backend = backend.as_mut();
    let mut engine = Engine::configured(
        &session.store_root,
        &session.state_dir,
        session.settings.clone(),
        Box::new(SystemClock),
        &session.hooks,
        (session.runner)(),
    );
    // As before any apply in this process: an apply or trial cut short earlier is settled
    // first.
    let report = match engine.recover(backend, (session.lid)()) {
        Ok(report) => report,
        Err(error) => {
            return refused(Failure::plain(format!(
                "cannot check for an interrupted apply: {error}"
            )));
        }
    };
    let (warnings, failed) = recovery_notes(&report);
    if failed {
        return refused(Failure::plain(warnings.join("; ")));
    }
    let request = ApplyRequest {
        source,
        save: true,
        lid: (session.lid)(),
        expect: Some(
            expected(seen)
                .into_iter()
                .map(|m| (m.monitor, m.connector))
                .collect(),
        ),
    };
    let timeout = Duration::from_secs(timeout_secs.into());
    let started = match engine.trial_apply_for(backend, &request, timeout) {
        Ok(started) => started,
        Err(EngineError::SetupChanged) => return changed_meanwhile(session, out),
        Err(error) => return refused(Failure::of_engine(&error)),
    };
    let deadline = started.deadline;
    if let Some(guard) = guard.as_mut() {
        guard.until(session, deadline);
    }
    let mut warnings = warnings;
    let panel_modes = started.panel_modes.iter();
    warnings.extend(panel_modes.map(|panel| RecordProblem::from(panel).to_string()));
    warnings.push(NO_DAEMON_NOTE.to_owned());
    let (commands, received) = mpsc::channel();
    let (done, finished) = mpsc::channel::<()>();
    send(
        out,
        Update::Started {
            control: Arc::new(Control {
                way: Way::Direct(Worker {
                    commands: Some(commands),
                    done: std::sync::Mutex::new(finished),
                }),
            }),
            deadline,
            timeout_secs,
            warnings,
        },
    );
    loop {
        let lid = (session.lid)();
        let wait = deadline.saturating_duration_since(Instant::now());
        // Whether a take-back here is one because the time is up: only a confirm that came
        // too late, or the timer, takes the trial back then.
        let (result, reply, expired) = match received.recv_timeout(wait) {
            Ok(Command::Confirm(reply)) => (engine.confirm(backend, lid), Some(reply), true),
            Ok(Command::Revert(reply)) => (engine.revert(backend, lid), Some(reply), false),
            // Nobody can keep it any more.
            Err(mpsc::RecvTimeoutError::Disconnected) => (engine.revert(backend, lid), None, false),
            Err(mpsc::RecvTimeoutError::Timeout) => match engine.poll(backend, lid) {
                Ok(None) => continue,
                Ok(Some(end)) => (Ok(end), None, true),
                Err(error) => (Err(error), None, true),
            },
        };
        // Read while the lock is held: nothing else writes it meanwhile.
        let record = record_left(&session.state_dir);
        let over = engine.trial_deadline().is_none();
        let (answer, ended) = settle(result, over, expired, record);
        if let Some(reply) = reply {
            let _ = reply.send(answer);
        }
        if let Some(ended) = ended {
            // Let go first, so that the next trial the window starts finds the lock free.
            if let Some(guard) = guard.take() {
                guard.done();
            }
            send(out, Update::Ended(ended));
            drop(done);
            return;
        }
    }
}

/// What the engine's answer means for the one who asked, and how the trial ended, if it
/// did (`over`). `expired` says whether the trial was being taken back because its time
/// was up (the timer, a late confirm) rather than on request. `record` is what is left of
/// the trial's record now.
fn settle(
    result: Result<TrialEnd, EngineError>,
    over: bool,
    expired: bool,
    record: Record,
) -> (Answer, Option<Ended>) {
    match result {
        Ok(TrialEnd::Confirmed(_, problems)) => (
            Ok(problems.iter().map(ToString::to_string).collect()),
            Some(Ended::Confirmed),
        ),
        Ok(TrialEnd::Reverted {
            reason,
            record_problem,
        }) => {
            let warnings = record_problem.iter().map(ToString::to_string).collect();
            let (answer, ended) = back(reason == RevertReason::Expired, warnings);
            (answer, Some(ended))
        }
        // Confirmed, then the save failed: the layout stays.
        Err(error @ EngineError::Save(_)) => {
            (Err(Failure::of_engine(&error)), Some(Ended::Confirmed))
        }
        Err(error) if over => {
            let (answer, ended) = take_back_failed(&error, expired, record);
            (answer, Some(ended))
        }
        Err(error) => (Err(Failure::of_engine(&error)), None),
    }
}

/// The layout from before the trial is back (`warnings`, one line each, did not stop
/// that): the answer to the one who asked, and the end.
fn back(expired: bool, warnings: Vec<String>) -> (Answer, Ended) {
    if expired {
        (
            Err(Failure::plain("too late: the time was up")),
            Ended::TimedOut(warnings),
        )
    } else {
        (Ok(Vec::new()), Ended::Reverted(warnings))
    }
}

/// How a trial ended whose take-back failed with `error`, judged as the daemon judges it,
/// with the answer to the one who asked. Every sentence said of the screen must be known
/// to be true:
///
/// - The connection to the display was lost while the record stays: the screen is unknown
///   and the next recovery takes the trial back ([`Ended::RevertPending`]).
/// - The rollback failed and the recovery the engine ran at once brought the layout from
///   before back, leaving an output lit (one its rescue switched on included): taken back,
///   with a warning.
/// - The rollback failed and the recovery did not do that, or after another failure a dark
///   screen was lit: the screen is not known for
///   sure ([`Ended::RevertUnsure`]).
/// - Otherwise the take-back failed in a known state, its rollback put the trial's layout
///   back and the record is gone: it is still shown ([`Ended::RevertFailed`]).
fn take_back_failed(error: &EngineError, expired: bool, record: Record) -> (Answer, Ended) {
    let why = error_message(error);
    let EngineError::Apply {
        error: apply,
        recovery,
        ..
    } = error
    else {
        return failed_take_back(error, SCREEN_UNSURE, Ended::RevertUnsure(why, record));
    };
    let pending = || failed_take_back(error, SCREEN_UNKNOWN, Ended::RevertPending(why.clone()));
    let unsure = || {
        let ended = Ended::RevertUnsure(why.clone(), record);
        failed_take_back(error, SCREEN_UNSURE, ended)
    };
    match (apply, recovery.as_deref()) {
        (ApplyError::Backend(BackendError::ConnectionLost(_)), _) => pending(),
        (ApplyError::RollbackFailed { .. }, Some(Ok(report))) if previous_back(report) => {
            let mut warning = format!(
                "taking the layout back failed at first ({apply}); the recovery that followed \
                 brought the layout from before the trial back"
            );
            // What the rescue did and a record left behind, not the record's outcome
            // said above.
            let (rest, _) = recovery_notes(&RecoveryReport {
                record: None,
                ..report.clone()
            });
            for note in rest {
                warning.push_str("; ");
                warning.push_str(&note);
            }
            back(expired, vec![warning])
        }
        (ApplyError::RollbackFailed { .. }, Some(Err(recovered)))
            if lost_with_record(recovered) =>
        {
            pending()
        }
        (ApplyError::RollbackFailed { .. }, _) => unsure(),
        // A dark screen was lit, or lighting one failed: the trial's layout is not what
        // is shown.
        (_, Some(Ok(report))) if report.rescue.is_some() => unsure(),
        _ => failed_take_back(error, SCREEN_TRIAL_SHOWN, Ended::RevertFailed(why.clone())),
    }
}

/// What the dialog says the screen shows after a take-back that failed, by its end.
const SCREEN_TRIAL_SHOWN: &str = "The layout on trial is still shown, unsaved.";
const SCREEN_UNKNOWN: &str =
    "The connection to the display was lost: what the screen shows is unknown.";
const SCREEN_UNSURE: &str = "What the screen shows now is not known for sure.";

fn failed_take_back(error: &EngineError, screen: &str, ended: Ended) -> (Answer, Ended) {
    let mut failure = Failure::of_engine(error);
    failure.screen = Some(screen.to_owned());
    (Err(failure), ended)
}

/// Whether a recovery run after a failed rollback brought the layout from before back and
/// left an output lit, as the daemon's take-back judges it.
fn previous_back(report: &RecoveryReport) -> bool {
    matches!(
        report.record,
        Some(RecordOutcome::PreviousShown | RecordOutcome::Reapplied(Ok(())))
    ) && !recovery_notes(report).1
}

/// Whether a recovery failed on a lost connection before it settled the record, which
/// then stays for the next recovery.
fn lost_with_record(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::Query(BackendError::ConnectionLost(_))
            | EngineError::Apply {
                error: ApplyError::Backend(BackendError::ConnectionLost(_)),
                ..
            }
    )
}

#[cfg(test)]
mod tests;
