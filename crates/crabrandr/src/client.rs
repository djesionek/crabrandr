//! A blocking client for the daemon protocol. Library code stays runtime-free
//! (IMPLEMENTATION §1), so this uses plain `std` sockets with timeouts.
//!
//! # Where an apply goes (R-DMN-7)
//!
//! While a daemon runs, layouts are applied through it, so it never mistakes them for
//! changes made outside crabrandr. [`route`] decides: [`Route::Daemon`] when a daemon answers
//! on the socket, [`Route::Direct`] when none runs, and an error when one may run but cannot
//! be used. [`Route::apply`] then applies either way and reports the same
//! [`ApplyOutcome`]. A refusal by the daemon is a [`Refused`] inside the `anyhow::Error`;
//! for `apply_failed` its body carries the [`ApplyFailure`](crate::protocol::ApplyFailure).

use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::Path,
    time::Duration,
};

use anyhow::{Context, bail};
use crabrandr_core::{backend::DisplayBackend, config::HooksConfig, store::ProfileStore};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{
    apply_lock,
    engine::{
        ApplyRequest, Engine, EngineError, LayoutSource, RecordOutcome, RecoveryReport, SaveResult,
        Settings, SystemClock,
    },
    hooks::{MIN_HOOK_TIMEOUT, OUTPUT_GRACE, ProcessRunner},
    paths::{self, RuntimeDirError},
    protocol::{
        ApplyParams, ApplyResult, Call, ErrorBody, Event, ExpectedMonitor, HelloParams,
        HelloResult, MAX_LINE_BYTES, NoParams, PAUSE_WAIT, Request, Response, RevertResult,
        SaveKind, StatusResult, Target, TrialApplyParams, TrialApplyResult,
    },
};

/// How long a request may wait for the daemon's answer.
pub const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// The daemon answered with an error. Its `Display` is the one line for the user; the body
/// holds the code and, for `apply_failed`, where the apply failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the daemon refused: {} ({:?})", .0.message, .0.code)]
pub struct Refused(pub ErrorBody);

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    timeout: Duration,
    /// The longest the hooks of one apply may take ([`hook_wait`]); part of
    /// [`apply_timeout`]. Zero until [`Client::set_hook_wait`].
    hook_wait: Duration,
    /// The longest an apply may take without its hooks; part of [`apply_timeout`].
    apply_bound: Duration,
    /// The bound the daemon reported in its last `hello`, if it reports one. It replaces
    /// the estimate made of the two above.
    reported_bound: Option<Duration>,
    /// Events that arrived while waiting for an answer.
    events: VecDeque<Event>,
}

/// To wait, without a call under way, until the daemon closes the connection: it can be read
/// then. So it can when an event arrives, after [`Client::subscribe`].
impl AsFd for Client {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.writer.as_fd()
    }
}

impl Client {
    /// Connects to the socket. `Ok(None)` when no daemon listens there. The directory of the
    /// socket must be private to the user, or this fails without connecting.
    pub fn connect(socket: &Path) -> anyhow::Result<Option<Self>> {
        Self::connect_with_timeout(socket, IO_TIMEOUT)
    }

    pub fn connect_with_timeout(socket: &Path, timeout: Duration) -> anyhow::Result<Option<Self>> {
        match paths::check_socket_dir(socket) {
            Ok(()) => {}
            Err(RuntimeDirError::Unreadable { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
        let stream = match UnixStream::connect(socket) {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(error).context(format!("cannot connect to {}", socket.display()));
            }
        };
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Some(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            next_id: 1,
            timeout,
            hook_wait: Duration::ZERO,
            apply_bound: PAUSE_WAIT,
            reported_bound: None,
            events: VecDeque::new(),
        }))
    }

    /// The next line from the daemon, as JSON.
    fn read_value(&mut self) -> anyhow::Result<Value> {
        let mut line = Vec::new();
        let read = (&mut self.reader)
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .context("the daemon did not answer")?;
        if read == 0 {
            bail!("the daemon closed the connection");
        }
        serde_json::from_slice(&line).context("unreadable daemon message")
    }

    /// Sends one request and returns its `result`; an error answer becomes an `Err`. Events
    /// that arrive first are kept for [`Client::next_event`].
    pub fn call(&mut self, call: Call) -> anyhow::Result<Value> {
        self.call_within(call, self.timeout)
    }

    /// [`Client::call`] with `timeout` as the wait for the answer.
    fn call_within(&mut self, call: Call, timeout: Duration) -> anyhow::Result<Value> {
        self.writer.set_read_timeout(Some(timeout))?;
        let result = self.call_inner(call);
        // The reader is a clone of the same socket; restore the usual wait.
        self.writer.set_read_timeout(Some(self.timeout))?;
        result
    }

    fn call_inner(&mut self, call: Call) -> anyhow::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request { id, call })?;
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .context("cannot reach the daemon")?;
        loop {
            let value = self.read_value()?;
            if value.get("id").is_none() && value.get("event").is_some() {
                self.events.push_back(serde_json::from_value(value)?);
                continue;
            }
            return match serde_json::from_value::<Response>(value)
                .context("unreadable daemon answer")?
            {
                Response::Ok { id: got, result } if got == id => Ok(result),
                // An error to a line the daemon could not read has no id.
                Response::Err { id: got, error } if got.is_none_or(|got| got == id) => {
                    Err(Refused(error).into())
                }
                _ => bail!("the daemon answered a different request"),
            };
        }
    }

    /// `hello`, with the versions this build speaks.
    pub fn hello(&mut self) -> anyhow::Result<HelloResult> {
        let result = self.call(Call::Hello(HelloParams::current()))?;
        let hello: HelloResult = serde_json::from_value(result)?;
        self.reported_bound = hello.apply_bound_ms.map(Duration::from_millis);
        Ok(hello)
    }

    pub fn status(&mut self) -> anyhow::Result<StatusResult> {
        Ok(serde_json::from_value(
            self.call(Call::Status(NoParams {}))?,
        )?)
    }

    /// `pause`: the daemon stops applying layouts by itself. Pausing a paused daemon is not
    /// an error.
    pub fn pause(&mut self) -> anyhow::Result<()> {
        // The daemon answers only once a running apply is done.
        let wait = pause_timeout(self.timeout);
        self.call_within(Call::Pause(NoParams {}), wait)?;
        Ok(())
    }

    /// `resume`, the opposite of [`Client::pause`].
    pub fn resume(&mut self) -> anyhow::Result<()> {
        self.call(Call::Resume(NoParams {}))?;
        Ok(())
    }

    /// Sets the usual wait for an answer or an event from now on, such as a long one for a
    /// connection that only waits for events. Requests that may apply wait longer, as
    /// [`apply_timeout`] says.
    pub fn set_timeout(&mut self, timeout: Duration) -> anyhow::Result<()> {
        self.writer.set_read_timeout(Some(timeout))?;
        self.writer.set_write_timeout(Some(timeout))?;
        self.timeout = timeout;
        Ok(())
    }

    /// Sets how long the hooks of one apply may take, as [`hook_wait`] gives it. The daemon
    /// runs the hooks of every apply (R-DMN-4), so a request that may apply waits that much
    /// longer for its answer. Only for a daemon that does not report its bound in `hello`.
    pub fn set_hook_wait(&mut self, hook_wait: Duration) {
        self.hook_wait = hook_wait;
    }

    /// Tests forget what the daemon reported, as if it were too old to report it.
    #[cfg(test)]
    pub(crate) fn forget_reported_bound(&mut self) {
        self.reported_bound = None;
    }

    /// Tests stand in a short apply bound for [`PAUSE_WAIT`], to see the wait run out.
    #[cfg(test)]
    pub(crate) fn set_apply_bound(&mut self, apply_bound: Duration) {
        self.apply_bound = apply_bound;
    }

    /// `apply`: applies `target` and, with `save`, saves it for the setup (R-PROF-7). Waits
    /// for the answer as long as the daemon says it may take, or [`apply_timeout`] when it
    /// does not say.
    pub fn apply(&mut self, target: Target, save: bool) -> anyhow::Result<ApplyResult> {
        self.apply_call(Call::Apply(ApplyParams { target, save }))
    }

    /// `trial_apply`: applies `target` unsaved; the daemon takes it back unless
    /// [`Client::confirm`] comes within `timeout_secs` (R-GUI-3). The answer says the
    /// timeout the daemon uses: at least one second.
    pub fn trial_apply(
        &mut self,
        target: Target,
        timeout_secs: u32,
    ) -> anyhow::Result<TrialApplyResult> {
        self.trial_apply_expecting(target, timeout_secs, None)
    }

    /// [`Client::trial_apply`] of a layout made for the monitors in `expect` (R-GUI-8): when
    /// the daemon finds others, nothing is applied and the error's code is
    /// [`ErrorCode::SetupChanged`](crate::protocol::ErrorCode::SetupChanged). A daemon
    /// older than the field refuses it with `invalid_params`, so nothing is applied then
    /// either.
    pub fn trial_apply_expecting(
        &mut self,
        target: Target,
        timeout_secs: u32,
        expect: Option<Vec<ExpectedMonitor>>,
    ) -> anyhow::Result<TrialApplyResult> {
        self.apply_call(Call::TrialApply(TrialApplyParams {
            target,
            timeout_secs,
            expect,
        }))
    }

    /// `confirm`: keeps the trial's layout and saves it as an apply would. A confirmation
    /// at or after the deadline is refused with `invalid_state`: the trial was taken back.
    pub fn confirm(&mut self) -> anyhow::Result<ApplyResult> {
        self.apply_call(Call::Confirm(NoParams {}))
    }

    /// `revert`: takes the trial back now. After the daemon took it back at its deadline,
    /// with nothing applied since, this succeeds with a warning that says so.
    pub fn revert(&mut self) -> anyhow::Result<RevertResult> {
        self.apply_call(Call::Revert(NoParams {}))
    }

    /// A call that may apply a layout, so may wait for an apply to finish. A daemon that
    /// reports its bound is asked again right before the call, as the applies queued in it
    /// change; the wait is the usual one plus that bound. For an older daemon it is the
    /// estimate made here ([`apply_timeout`]). When the wait runs out, the error says that
    /// the daemon may still apply.
    fn apply_call<T: DeserializeOwned>(&mut self, call: Call) -> anyhow::Result<T> {
        if self.reported_bound.is_some() {
            // Nothing is sent but the `hello`, so a failure here applies nothing.
            self.hello().map_err(|error| {
                if timed_out(&error) {
                    anyhow::anyhow!(
                        "the daemon did not answer within {} s; the request to apply was not \
                         sent, so nothing was applied",
                        whole_seconds(self.timeout)
                    )
                } else {
                    error.context("the request to apply was not sent")
                }
            })?;
        }
        let wait = match self.reported_bound {
            Some(bound) => self.timeout.saturating_add(bound),
            None => apply_timeout(self.timeout, self.hook_wait, self.apply_bound),
        };
        let result = self.call_within(call, wait).map_err(|error| {
            if timed_out(&error) {
                anyhow::anyhow!(
                    "the daemon did not answer within {} s; it may still apply the layout, \
                     see `crabrandr status`",
                    whole_seconds(wait)
                )
            } else {
                error
            }
        })?;
        serde_json::from_value(result).context("unreadable daemon answer")
    }

    /// `subscribe`: events arrive from now on, see [`Client::next_event`].
    pub fn subscribe(&mut self) -> anyhow::Result<()> {
        self.call(Call::Subscribe(NoParams {}))?;
        Ok(())
    }

    /// The next event, waiting for it. An event type this build does not know is
    /// [`Event::Unknown`].
    pub fn next_event(&mut self) -> anyhow::Result<Event> {
        if let Some(event) = self.events.pop_front() {
            return Ok(event);
        }
        let value = self.read_value()?;
        if value.get("id").is_none() && value.get("event").is_some() {
            Ok(serde_json::from_value(value)?)
        } else {
            bail!("the daemon sent an answer where an event was expected")
        }
    }
}

/// Whether `error` is a wait for the daemon that ran out.
fn timed_out(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
        })
    })
}

/// `duration` in seconds, rounded up.
fn whole_seconds(duration: Duration) -> u64 {
    duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

/// How long a client with the usual `timeout` waits for the answer to `pause`: the daemon
/// may hold it for [`PAUSE_WAIT`] while an apply finishes.
pub fn pause_timeout(timeout: Duration) -> Duration {
    timeout + PAUSE_WAIT
}

/// How long a client with the usual `timeout` waits for the answer to a request that may
/// apply, when the daemon is too old to report it in `hello`: the apply itself and one
/// queued before it, each its hooks (`hook_wait`, see [`hook_wait`]) plus `apply_bound` for
/// the rest ([`PAUSE_WAIT`], as `pause` assumes). It assumes the daemon's hooks are those of
/// the configuration file as it is now (the daemon reads it at its start) and at most one
/// apply queued ahead. Saturates instead of overflowing for a huge `hook_timeout_s`.
pub fn apply_timeout(timeout: Duration, hook_wait: Duration, apply_bound: Duration) -> Duration {
    timeout.saturating_add(hook_wait.saturating_add(apply_bound).saturating_mul(2))
}

/// The longest the hooks of one apply may take (R-DMN-4): every global hook (`hooks`) and
/// the hooks of the saved profile that has the most, before and after the layout, each for
/// its timeout (at least [`MIN_HOOK_TIMEOUT`]) plus [`OUTPUT_GRACE`]. The profile with the
/// most hooks stands for both the apply asked for and one queued before it, whichever
/// profiles they are. A profile that cannot be read cannot be applied and counts as none.
pub fn hook_wait(hooks: &HooksConfig, store_root: &Path) -> Duration {
    let profile_hooks = ProfileStore::new(store_root)
        .profiles()
        .list()
        .map(|listed| {
            listed
                .items
                .iter()
                .map(|stored| {
                    stored.value.hooks.pre_apply.len() + stored.value.hooks.post_apply.len()
                })
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let count = hooks.pre_apply.len() + hooks.post_apply.len() + profile_hooks;
    let each = Duration::from_secs(hooks.hook_timeout_s)
        .max(MIN_HOOK_TIMEOUT)
        .saturating_add(OUTPUT_GRACE);
    each.saturating_mul(u32::try_from(count).unwrap_or(u32::MAX))
}

/// What `status` shows about the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningDaemon {
    /// The crabrandr version of the daemon.
    pub version: String,
    pub status: StatusResult,
}

/// Asks the daemon on `socket` for its state; `None` when none runs.
pub fn daemon_state(socket: &Path) -> anyhow::Result<Option<RunningDaemon>> {
    daemon_state_with_timeout(socket, IO_TIMEOUT)
}

pub fn daemon_state_with_timeout(
    socket: &Path,
    timeout: Duration,
) -> anyhow::Result<Option<RunningDaemon>> {
    let Some(mut client) = Client::connect_with_timeout(socket, timeout)? else {
        return Ok(None);
    };
    let hello = client.hello()?;
    let status = client.status()?;
    Ok(Some(RunningDaemon {
        version: hello.daemon,
        status,
    }))
}

/// Where requests to apply go: see the [module docs](self).
pub enum Route {
    /// A daemon runs and agreed on a protocol version.
    Daemon(Client),
    /// No daemon runs: the engine runs in this process.
    Direct,
}

/// Decides where applies go, given the daemon's socket (`None` when there is no place for
/// one, so no daemon can run). A daemon that answers `hello` takes them, on the connection
/// opened here, so choosing the daemon and sending to it are one step: a daemon that stops
/// in between fails the send, which is reported and never turns into an in-process apply.
/// An error when a daemon may run but cannot be used, such as a socket directory others can
/// enter, a daemon that does not answer within `timeout`, or one that speaks no common
/// protocol version: applying in-process then would look like an external change to that
/// daemon.
///
/// [`Route::Direct`] is a snapshot: a daemon that starts right after it is not seen by that
/// apply, and the later of the two applies wins.
pub fn route(socket: Option<&Path>) -> anyhow::Result<Route> {
    route_with_timeout(socket, IO_TIMEOUT)
}

/// [`route`] with `timeout` for each exchange with the daemon.
pub fn route_with_timeout(socket: Option<&Path>, timeout: Duration) -> anyhow::Result<Route> {
    let Some(socket) = socket else {
        return Ok(Route::Direct);
    };
    let context = "cannot tell whether a daemon is running";
    let Some(mut client) = Client::connect_with_timeout(socket, timeout).context(context)? else {
        return Ok(Route::Direct);
    };
    client.hello().context(context)?;
    Ok(Route::Daemon(client))
}

/// What an in-process apply works with; the daemon route uses only `store_root`, to read an
/// unbound layout.
pub struct Direct<'a> {
    pub backend: &'a mut dyn DisplayBackend,
    /// The directory holding `profiles/` and `layouts/`.
    pub store_root: &'a Path,
    /// Where the engine keeps its record of an apply under way.
    pub state_dir: &'a Path,
    pub settings: Settings,
    /// The `[hooks]` table of the configuration (R-DMN-4).
    pub hooks: &'a HooksConfig,
    /// What runs the hooks.
    pub runner: Box<dyn ProcessRunner>,
}

/// A finished apply, whichever way it went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// The fingerprint of the setup the layout was applied to.
    pub fingerprint: String,
    /// Whether and where the layout was saved (R-PROF-7).
    pub saved: SaveResult,
    /// Problems that did not make the apply fail, one line each.
    pub warnings: Vec<String>,
}

impl Route {
    /// Applies `request` the way [`route`] chose. Through the daemon, the daemon reads the
    /// lid and its configuration itself, and `request.lid` is not sent.
    pub fn apply(
        &mut self,
        request: &ApplyRequest,
        direct: Direct<'_>,
    ) -> anyhow::Result<ApplyOutcome> {
        match self {
            Self::Daemon(client) => {
                let target = target_for(direct.store_root, &request.source)?;
                client.set_hook_wait(hook_wait(direct.hooks, direct.store_root));
                let result = client.apply(target, request.save)?;
                Ok(outcome_of(result))
            }
            Self::Direct => apply_direct(request, direct),
        }
    }
}

/// The protocol target for an engine source. An unbound layout has no target kind of its
/// own: it is read from the store here and sent as a layout, which the engine treats alike.
pub fn target_for(store_root: &Path, source: &LayoutSource) -> anyhow::Result<Target> {
    Ok(match source {
        LayoutSource::Profile(name) => Target::Profile { name: name.clone() },
        LayoutSource::Layout(layout) => Target::Layout {
            layout: layout.clone(),
        },
        LayoutSource::Unbound(name) => Target::Layout {
            layout: ProfileStore::new(store_root)
                .layouts()
                .load(name)?
                .value
                .layout,
        },
    })
}

/// The daemon's answer as an [`ApplyOutcome`]. This daemon always sends the fingerprint;
/// it is empty only for an answer without one.
pub fn outcome_of(result: ApplyResult) -> ApplyOutcome {
    let saved = match (result.save, result.profile) {
        (Some(SaveKind::Unchanged), Some(name)) => SaveResult::Unchanged(name),
        (Some(SaveKind::Created), Some(name)) => SaveResult::Created(name),
        (Some(SaveKind::Replaced), Some(name)) => SaveResult::Replaced(name),
        _ => SaveResult::Off,
    };
    ApplyOutcome {
        fingerprint: result.fingerprint.unwrap_or_default(),
        saved,
        warnings: result.warnings,
    }
}

/// Applies in this process, through the engine as the daemon builds it
/// ([`Engine::configured`]), so the same hooks run (R-DMN-4). First the engine's recovery
/// runs, as at any start: an apply or a trial cut short earlier, with no daemon to take it
/// back, is settled before the new one, and reported as warnings. When that leaves the
/// screen in doubt (taking the earlier apply back failed, or lighting a dark screen did),
/// nothing new is applied and the error says what happened. The [`apply_lock`] is held
/// throughout; when another process holds it, nothing is applied.
pub fn apply_direct(request: &ApplyRequest, direct: Direct<'_>) -> anyhow::Result<ApplyOutcome> {
    let _lock = apply_lock::try_take(direct.state_dir)
        .with_context(|| {
            format!(
                "cannot take the lock {}",
                apply_lock::path(direct.state_dir).display()
            )
        })?
        .ok_or_else(|| anyhow::anyhow!("{}; nothing was applied", apply_lock::BUSY))?;
    let mut engine = Engine::configured(
        direct.store_root,
        direct.state_dir,
        direct.settings,
        Box::new(SystemClock),
        direct.hooks,
        direct.runner,
    );
    let report = engine
        .recover(direct.backend, request.lid)
        .map_err(|error| anyhow::anyhow!("cannot check for an interrupted apply: {error}"))?;
    let (mut warnings, failed) = recovery_notes(&report);
    if failed {
        bail!("{}", warnings.join("; "));
    }
    let applied = engine
        .apply(direct.backend, request)
        .map_err(|error| anyhow::anyhow!(error_message(&error)))?;
    warnings.extend(applied.problems.iter().map(ToString::to_string));
    Ok(ApplyOutcome {
        fingerprint: applied.fingerprint.to_string(),
        saved: applied.saved,
        warnings,
    })
}

/// What a recovery did that the user should hear about, one line each, and whether it left
/// the screen in doubt.
pub fn recovery_notes(report: &RecoveryReport) -> (Vec<String>, bool) {
    let mut notes = Vec::new();
    let mut failed = false;
    match &report.record {
        None | Some(RecordOutcome::TargetShown | RecordOutcome::PreviousShown) => {}
        Some(RecordOutcome::Unreadable(why)) => notes.push(format!(
            "dropped an unreadable record of an earlier apply: {why}"
        )),
        Some(RecordOutcome::Reapplied(Ok(()))) => notes
            .push("an earlier apply was cut short; the layout from before it is back".to_owned()),
        Some(RecordOutcome::Reapplied(Err(error))) => {
            failed = true;
            notes.push(format!(
                "an earlier apply was cut short and its previous layout could not be restored: \
                 {error}"
            ));
        }
    }
    if let Some(rescue) = &report.rescue {
        notes.push(match &rescue.result {
            Ok(()) => format!("no output was lit; switched on {}", rescue.output),
            Err(error) => {
                failed = true;
                format!(
                    "no output was lit and switching on {} failed: {error}",
                    rescue.output
                )
            }
        });
    }
    notes.extend(report.record_problem.as_ref().map(ToString::to_string));
    (notes, failed)
}

/// An engine error as the one line the user reads, with what the engine did about it. The
/// in-process apply and the daemon both use it, so an error reads the same either way.
pub fn error_message(error: &EngineError) -> String {
    let mut message = error.to_string();
    if let EngineError::Apply {
        recovery,
        record_problem,
        ..
    } = error
    {
        match recovery.as_deref() {
            Some(Ok(report)) => {
                for line in recovery_notes(report).0 {
                    message.push_str("; ");
                    message.push_str(&line);
                }
            }
            Some(Err(error)) => message.push_str(&format!("; recovery failed: {error}")),
            None => {}
        }
        if let Some(problem) = record_problem {
            message.push_str(&format!("; {problem}"));
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use std::{io::Write, os::unix::net::UnixListener, thread};

    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn a_longer_timeout_waits_for_an_event_the_usual_one_gives_up_on() {
        let dir = TempDir::new();
        let socket = dir.socket();
        let listener = UnixListener::bind(&socket).unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(500));
            stream.write_all(b"{\"event\": \"paused\"}\n").unwrap();
            thread::sleep(Duration::from_secs(5));
        });
        let mut client = Client::connect_with_timeout(&socket, Duration::from_millis(100))
            .unwrap()
            .unwrap();
        assert!(client.next_event().is_err());

        client.set_timeout(Duration::from_secs(30)).unwrap();

        assert_eq!(client.next_event().unwrap(), Event::Paused);
    }
}
