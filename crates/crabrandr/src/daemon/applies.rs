//! The daemon's apply path (R-DMN-7, R-GUI-3): `apply`, `trial_apply`, `confirm` and
//! `revert` run the [engine](crate::engine) here, so the daemon knows every layout a client
//! asked for.
//!
//! [`Applies`] owns the engine and the connection to the display. The engine is built by
//! [`Engine::configured`] from the configuration's hooks, as the CLI builds its own, so the
//! hooks run on every apply whoever asked for it (R-DMN-4). Engine calls are blocking, so
//! every one runs on tokio's blocking pool, one at a time: a mutex around the engine puts all
//! applies, requested or automatic, in one queue. Each request runs in a task of its own, so
//! a client that disconnects in the middle cannot cut short what follows the apply (its
//! events, the timer of a trial).
//!
//! # Time
//!
//! The engine reads the time from a clock the daemon sets from the runtime's clock right
//! before each engine call; the trial's deadline is that time plus the timeout, and a tokio
//! timer fires at it. On a runtime with a paused clock (the tests) the whole trial runs in
//! virtual time.
//!
//! # Pause (R-DMN-5)
//!
//! Pause stops only the applies the daemon starts by itself ([`Applies::apply_automatic`],
//! for the match-and-apply loop): they take a permit from the [`PauseState`] through
//! [`Engine::apply_gated`], after the `pre_apply` hooks and right before the layout is
//! applied, and drop it before the `post_apply` hooks, so a hook never holds it. An apply a
//! client asks for (`apply`, `trial_apply`, `confirm`, `revert`) is the user's own choice and
//! runs while paused; it takes no permit, so `pause` never waits for it, a running trial
//! included. Recovery takes none either: it finishes what was cut short. Nor does the check
//! for a dark screen after a look (SPEC §7 case 7), which runs while paused (R-DMN-5). The
//! switch-off of disconnected outputs after a look (SPEC §7 case 12) takes none: while paused
//! it is held back and made on `resume`.
//!
//! # Shutdown
//!
//! [`Applies::stop`] waits for the engine call under way and lets no further one start:
//! whatever queued for the engine never gets it. It then takes back a trial that nobody has
//! confirmed, or whose revert is pending, as a daemon that is gone cannot time it (R-DMN-8).
//! A display that cannot be reached leaves the trial's record for the next start. Waiting
//! and reverting share one bounded time.
//!
//! # The connection to the display
//!
//! The daemon connects at start and runs [`Engine::recover`], which takes back a trial or
//! an apply cut short by a crash (SPEC §7 case 11) before any request is served. Before
//! that it takes the [`apply_lock`], and holds it until it exits, waiting while another
//! process holds it: an editor's trial without the daemon is that process's to end, and
//! is settled by whoever takes the lock after it. A display
//! that cannot be reached does not stop the daemon: requests then answer an `internal`
//! error that says so. When an engine call reports the connection lost, the backend is
//! dropped; the next request connects again, and runs the recovery first. Reconnecting with
//! a backoff and without waiting for a request is the match-and-apply loop's job
//! ([`MatchLoop`](super::MatchLoop)), through [`Applies::subscribe`].
//!
//! One case does not wait for that loop: a trial whose time is up while the display cannot
//! be reached (or whose revert lost the connection), or which the daemon began to take back
//! after a lost connection and could not yet, is *revert pending*. The daemon tries to
//! connect every [`REVERT_RETRY`] until it can, and the recovery then takes the trial back
//! (`trial_ended` with `timed_out`, or `reverted` if a `revert` asked before the deadline or
//! taking the trial back began before it).
//! The daemon keeps the trial's record in memory too, for [`Engine::recover_trial`] to use
//! should the one on disk be lost meanwhile. The trial is over only when the recovery says the
//! layout before it is back and no output is left dark; otherwise (the record cannot be
//! read for an I/O error, the layout before refused, a request failing) the connection is
//! dropped again and the revert stays pending for the next try. Meanwhile `status` reports
//! the trial as running and `revert_pending`, and a request to apply answers what is in the
//! way.
//!
//! A revert that can never succeed does not stay pending, since no try could take the trial
//! back and the user could apply nothing: a layout before that was applied again and failed with the record then removed, or
//! a record still unreadable [`UNREAD_LIMIT`] after a try first found it so (a try that
//! reads it starts that again). The trial ends as one whose
//! revert failed (R-DMN-7): unsaved, its layout still shown, `trial_ended` with
//! `revert_failed` and why, after the recovery ran the check for a dark screen. Applies are
//! accepted again. A revert that fails with the display reachable (on `revert`, at the
//! deadline, or on a late `confirm`) ends the same way, unless the engine's recovery after a
//! failed rollback brought the layout before back or left the record for another try.
//!
//! A `revert` that arrives after the daemon took a trial back (at its deadline, or by the
//! recovery finishing an earlier `revert`), with nothing applied since, is answered with
//! success and a warning that says the trial was already taken back: the user gets what they asked for. A `revert` or `confirm`
//! that arrives after a trial ended without its revert answers `internal`: the trial's
//! layout is still shown, and why; `status` says so too (`revert_failed`). An apply refused
//! before anything changed (or rolled back) does not end either state; a recovery on
//! reconnecting that settles a record (one left in place, say) ends both. A `revert` with no
//! trial behind it otherwise is `invalid_state`.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crabrandr_core::{
    backend::{ApplyError, BackendError, DisplayBackend, EventReceiver},
    config::{HooksConfig, MAX_CONFIRM_TIMEOUT_S},
    lid::LidReading,
    model::{ConnectorName, Fingerprint, MonitorId, Output, OutputConfig},
    recovery::{ApplyRecord, RecordKind},
};
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedMutexGuard, watch},
    task::AbortHandle,
};

use super::{
    Events, LookEnd, Notices, PauseState, Resumed,
    link::{Touching, Watched, WmLink},
};
use crate::{
    apply_lock,
    client::{error_message, hook_wait},
    engine::{
        ActiveProfile, ApplyRequest, Clock, Engine, EngineError, LayoutSource, MIN_CONFIRM_TIMEOUT,
        MatchAttempt, Matched, RecordOutcome, RecordProblem, RecoveryReport, SaveResult, SeenSetup,
        Settings, TrialEnd, any_enabled,
    },
    hooks::ProcessRunner,
    protocol::{
        Actor, ApplyFailure, ApplyParams, ApplyResult, ErrorCode, Event, ExpectedMonitor,
        PAUSE_WAIT, Response, RevertResult, SaveKind, SetupStatus, Target, TrialApplyParams,
        TrialApplyResult, TrialOutcome,
    },
};

pub(super) mod autosave;

pub(crate) use autosave::{External, Screen};

/// How often the daemon tries to reach the display again while a trial's revert is pending.
pub const REVERT_RETRY: Duration = Duration::from_secs(2);

/// How long the record of a trial whose revert is pending may stay unreadable (an I/O
/// error, say no permission), from the first try that found it so, before the trial ends as
/// one whose revert failed. It counts time, not tries, so a burst of requests cannot reach
/// it early. A display that cannot be reached has no such bound: it can come back.
pub const UNREAD_LIMIT: Duration = Duration::from_secs(60);

/// How often the daemon tries again to take the [`apply_lock`] another process holds.
const LOCK_RETRY: Duration = Duration::from_millis(200);

/// How long the lock is waited for before clients are told so: a short apply, by the CLI
/// say, is just waited out, and whoever asks meanwhile is served after it.
const LOCK_GRACE: Duration = Duration::from_secs(1);

/// The most time a stopping daemon needs left of its bound to start the revert of a trial:
/// a revert that process exit would cut between two requests to the display is worse than
/// one that is not started (R-DMN-8). A fifteenth of the bound when that is less.
const REVERT_MARGIN: Duration = Duration::from_secs(2);

/// The margin [`Applies::stop`] keeps for a bound of `wait`: [`REVERT_MARGIN`], or a
/// fifteenth of `wait` when that is less.
fn revert_margin(wait: Duration) -> Duration {
    REVERT_MARGIN.min(wait / 15)
}

/// Opens a connection to the display system: at start, and when a request finds the last
/// one lost.
pub type Connect = Box<dyn FnMut() -> anyhow::Result<Box<dyn DisplayBackend>> + Send>;

/// Reads the lid state now; `None` when it cannot be read.
pub type ReadLid = Box<dyn FnMut() -> Option<LidReading> + Send>;

/// What the daemon needs to apply layouts.
pub struct DisplayConfig {
    /// The directory holding `profiles/` and `layouts/`.
    pub store_root: PathBuf,
    /// Where the engine keeps its record of an apply under way.
    pub state_dir: PathBuf,
    pub settings: Settings,
    /// The `[hooks]` table of the configuration (R-DMN-4).
    pub hooks: HooksConfig,
    /// What runs the hooks: real processes in the daemon, a fake in tests.
    pub runner: Box<dyn ProcessRunner>,
    pub connect: Connect,
    pub lid: ReadLid,
    /// Where failures of what the daemon does by itself are told (R-Q-6).
    pub notices: Notices,
}

/// The engine's clock: the runtime's time, as read right before the engine call.
#[derive(Clone)]
struct RuntimeClock(Arc<Mutex<Instant>>);

impl RuntimeClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(tokio::time::Instant::now().into_std())))
    }

    /// Sets the time the engine sees to now. Runs on the runtime, so a paused clock is read.
    fn stamp(&self) {
        *self.0.lock().unwrap() = tokio::time::Instant::now().into_std();
    }
}

impl Clock for RuntimeClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

/// The engine and what it works on. Only ever used on the blocking pool, under the mutex.
struct Worker {
    /// Set while [`take_apply_lock`](Self::take_apply_lock) has waited a while.
    held_up: watch::Sender<bool>,
    engine: Engine,
    backend: Option<Box<dyn DisplayBackend>>,
    connect: Connect,
    lid: ReadLid,
    clock: RuntimeClock,
    /// The fingerprint of the setup the running trial was applied to, for `confirm`.
    trial_fingerprint: Option<String>,
    /// Taking a trial back waits for the display: its time is up, its revert lost the
    /// connection, or a try after a lost connection did not work. See the module docs.
    revert_pending: bool,
    /// Taking back the trial not yet over began before its deadline (a lost connection,
    /// say): however long it takes, it is not put down to its time being up.
    early: bool,
    /// The last trial was taken back without the `revert` at hand doing it (its time was
    /// up, or an earlier `revert` was finished by the recovery), and nothing was applied
    /// since: a `revert` that comes late succeeds with this warning.
    late_revert: Option<&'static str>,
    /// The trial not yet over, as the daemon remembers it should its record be lost.
    kept: Option<KeptTrial>,
    /// While a revert is pending: the engine applied the layout before again, which failed,
    /// and dropped the record (why). The trial is over once a try gets to the end; `kept`
    /// must not apply that layout again.
    dropped: Option<String>,
    /// A `revert` came before the deadline of the last trial: however it ends, it is not
    /// put down to its time being up.
    asked_back: bool,
    /// While a revert is pending: an earlier try brought the layout before the trial back,
    /// but something else (an output left dark) kept the revert pending.
    previous_back: bool,
    /// The last trial could not be taken back and never will be, and nothing was applied
    /// since: why. A `revert` or `confirm` answers it as an error; `status` shows it.
    revert_failed: Option<String>,
    /// While a revert is pending: when a try first found the record of the trial
    /// unreadable, since the last try that read it.
    unread_since: Option<Instant>,
    /// The last check for a dark screen after a look could not switch an output on. Shared
    /// with [`Applies`], to be read without waiting for the engine.
    rescue_failed: Arc<AtomicBool>,
    /// Events from reconnecting (a trial taken back by the recovery), for the call that
    /// reconnected to publish.
    events: Vec<Event>,
    /// Told of every apply, for the window manager task (R-WM-2).
    link: WmLink,
    notices: Notices,
    /// The [`apply_lock`] of `state_dir`, once taken; held until the daemon exits.
    apply_lock: Option<std::fs::File>,
    state_dir: PathBuf,
    /// The layout the daemon last knew to be on screen; `None` when it cannot tell. See
    /// [`autosave`].
    known: Option<Screen>,
    /// The switch-off of gone outputs a look made while paused held back (SPEC §7 case
    /// 12), until the daemon resumes or a look sees another setup or layout. The user's
    /// apply or trial changes the layout, as it switches gone outputs off itself.
    gone_held: Option<OnScreen>,
    /// How many of the applies and trials clients asked for ([`Applies::asked`]) were begun.
    begun: u64,
}

/// What was on screen when it was noted, for something put off (a switch-off held back by the
/// pause, another try of an apply): what the user changes on screen afterwards wins
/// (R-DMN-5, R-DMN-1).
#[derive(Debug, Clone, PartialEq, Eq)]
struct OnScreen {
    setup: Fingerprint,
    screen: Shown,
}

/// What every output shows, disconnected ones included.
type Shown = BTreeMap<ConnectorName, OutputConfig>;

fn shown(outputs: &[Output]) -> Shown {
    outputs
        .iter()
        .map(|output| (output.connector.clone(), output.current))
        .collect()
}

/// How the screen compares with an [`OnScreen`] noted before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Still {
    Shown,
    OtherLayout,
    OtherSetup,
}

impl Worker {
    /// Takes the [`apply_lock`] unless it is held already, waiting while another process
    /// holds it, until `stopping`: `false` then. A lock that cannot be taken for another
    /// reason is logged, and the daemon goes on without it (SPEC §7 case 11).
    fn take_apply_lock(&mut self, stopping: &AtomicBool) -> bool {
        if self.apply_lock.is_some() {
            return true;
        }
        let mut waiting: Option<Instant> = None;
        let taken = loop {
            match apply_lock::try_take(&self.state_dir) {
                Ok(Some(file)) => {
                    if waiting.is_some() {
                        tracing::info!("the other process is done; going on");
                    }
                    self.apply_lock = Some(file);
                    break true;
                }
                Ok(None) if waiting.is_none() => {
                    waiting = Some(Instant::now());
                    tracing::info!(
                        "another crabrandr process applies a layout or runs a trial (an editor \
                         without the daemon, say); waiting until it is done"
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %apply_lock::path(&self.state_dir).display(),
                        "cannot take the apply lock; going on without it"
                    );
                    break true;
                }
            }
            if stopping.load(Ordering::SeqCst) {
                break false;
            }
            if waiting.is_some_and(|since| since.elapsed() >= LOCK_GRACE) {
                self.held_up
                    .send_if_modified(|held| !std::mem::replace(held, true));
            }
            std::thread::sleep(LOCK_RETRY);
        };
        self.held_up.send_replace(false);
        taken
    }

    /// Makes sure there is a connection: when there is none, connects and runs the
    /// recovery before anything else. The error is for the client.
    fn ensure_backend(&mut self) -> Result<(), String> {
        if self.backend.is_some() {
            return Ok(());
        }
        let backend =
            (self.connect)().map_err(|error| format!("cannot reach the display: {error}"))?;
        // What the display showed while the daemon could not see it is nobody's it knows.
        self.known = None;
        let mut backend: Box<dyn DisplayBackend> = Box::new(Watched {
            backend,
            link: self.link.clone(),
        });
        let lid = (self.lid)();
        let trial = self.engine.trial_deadline();
        let taking_back = trial.is_some() || self.revert_pending;
        // Noted before the recovery, which may fail and leave it to a later try.
        self.early |= trial.is_some_and(|deadline| self.clock.now() < deadline);
        // Taking back the user's trial is their apply; anything else the recovery puts on
        // screen is the daemon's own (R-DMN-5).
        let automatic = (!taking_back).then(|| self.link.automatically());
        // The copy stands in for a lost record, but not once the engine removed it: the
        // layout before came back, or failed for good.
        let recovered = match &self.kept {
            Some(kept) if taking_back && !self.previous_back && self.dropped.is_none() => {
                self.engine.recover_trial(&mut *backend, lid, &kept.record)
            }
            _ => self.engine.recover(&mut *backend, lid),
        };
        drop(automatic);
        log_recovery(&recovered);
        if !taking_back && settled_record(&recovered) {
            // A record left after a trial ended unreverted was used: the screen no longer
            // follows from that trial, so nothing more is said about it.
            self.revert_failed = None;
            self.late_revert = None;
        }
        if let Err(error) = &recovered
            && connection_lost(error)
        {
            if taking_back {
                // What the recovery did before the connection went still counts: a layout
                // before brought back is remembered for the next try.
                let _ = self.trial_back(&recovered);
            }
            return Err(format!("cannot reach the display: {error}"));
        }
        if !taking_back {
            self.backend = Some(backend);
            return Ok(());
        }
        // The recovery was to take back the trial, whether it ran in this daemon or its
        // revert was pending. The engine forgot the trial either way.
        match self.trial_back(&recovered) {
            Ok(()) => {}
            Err(NotBack::Transient(why)) => {
                // The trial's layout may still be shown: the revert stays pending, and the
                // next try connects again and runs the recovery again.
                tracing::error!(%why, "the trial could not be taken back; trying again");
                self.revert_pending = true;
                return Err(format!("the trial could not be taken back: {why}"));
            }
            Err(NotBack::Permanent(why)) => {
                // No try can take the trial back: it ends unsaved with its layout on screen,
                // as after a failed revert (R-DMN-7). The recovery ran the check for a dark
                // screen (SPEC §7 case 7); applies are accepted again.
                let ended = self.end_unreverted(why);
                self.events.push(ended);
                self.backend = Some(backend);
                return Ok(());
            }
        }
        let ended = self.end_reverted(if self.early {
            TrialOutcome::Reverted
        } else {
            TrialOutcome::TimedOut
        });
        self.events.push(ended);
        self.backend = Some(backend);
        Ok(())
    }

    /// Switches one output on if the look that just ended (`result`; `looked` is false for
    /// another automatic apply) left no output lit (SPEC §7 case 7). Pause does not hold
    /// this back (R-DMN-5). `setup_unchanged` says the look saw the fingerprint the one
    /// before it saw, or could not tell; `setup` is the fingerprint it saw. Then switches
    /// off the outputs that are enabled though disconnected (SPEC §7 case 12) if the setup changed,
    /// or holds that back while `paused`.
    fn rescue_after_look(
        &mut self,
        looked: bool,
        setup_unchanged: bool,
        setup: Option<&Fingerprint>,
        paused: bool,
        result: &Result<Matched, EngineError>,
        lid: Option<LidReading>,
    ) {
        if !looked {
            return;
        }
        // A switch-off held back by the pause is made by the first look at its setup after
        // the resume, when one is owed; a look at another setup, or one that finds the
        // screen changed since, drops it.
        let held = self
            .gone_held
            .take()
            .filter(|held| self.still_shown(held, lid) == Some(Still::Shown));
        if !setup_unchanged {
            self.release_rescue_hold();
        }
        match result {
            // The layout wanted is on screen.
            Ok(
                Matched::Applied { .. }
                | Matched::AlreadyShown { .. }
                | Matched::PresetShown { .. },
            ) => {
                self.release_rescue_hold();
                return;
            }
            // A trial runs, which ends by itself.
            Err(EngineError::TrialInProgress) => return,
            _ => {}
        }
        // Without a connection, the recovery on reconnecting makes the check.
        if self.backend.is_none() {
            return;
        }
        // A check that failed is not repeated for the changes its own rollback reports,
        // which would go on for ever. An output that is enabled again ends that.
        if self.rescue_failed.load(Ordering::SeqCst) {
            self.release_rescue_hold_if_lit();
            return;
        }
        let (engine, backend) = self.parts();
        let rescued = engine.rescue_after_look(backend, lid, setup_unchanged);
        self.check_connection(&rescued);
        let failed = matches!(&rescued, Ok(Some(rescue)) if rescue.result.is_err());
        self.rescue_failed.store(failed, Ordering::SeqCst);
        match rescued {
            Ok(None) => {
                // A setup the loop takes as unchanged, or one the user keeps (R-DMN-5).
                let due = (!setup_unchanged || held.is_some())
                    && !matches!(result, Ok(Matched::SameSetup));
                if paused {
                    // Nothing changes on screen while paused: done on `resume`. A look
                    // that has nothing new to say keeps what an earlier one noted.
                    self.gone_held = if due { self.on_screen(setup) } else { held };
                } else if due {
                    self.gone_outputs_off();
                }
            }
            Ok(Some(rescue)) => {
                tracing::warn!(?rescue, "no output was lit");
                self.forget_last_trial(&Ok::<_, EngineError>(()));
            }
            Err(error) => tracing::error!(%error, "cannot check that an output is lit"),
        }
    }

    /// Switches off the outputs that are still enabled though disconnected (SPEC §7 case
    /// 12), after a look at a setup that changed. Only then: on the same setup, an
    /// output that the user lit again is theirs, and an apply that fails is not repeated
    /// for the changes its own rollback reports.
    fn gone_outputs_off(&mut self) {
        let (engine, backend) = self.parts();
        let switched = engine.gone_outputs_off(backend);
        self.check_connection(&switched);
        // Only an apply may have changed the screen.
        if !matches!(switched, Ok(None)) {
            self.forget_last_trial(&switched);
        }
        match switched {
            Ok(None) => {}
            Ok(Some(outputs)) => {
                tracing::info!(?outputs, "switched off outputs that are disconnected");
            }
            Err(error) => {
                tracing::error!(%error, "cannot switch off the outputs that are disconnected");
            }
        }
    }

    /// What is on screen now, on `setup`: for a switch-off to hold back, or another try.
    fn on_screen(&self, setup: Option<&Fingerprint>) -> Option<OnScreen> {
        let outputs = self.backend.as_deref()?.query().ok()?;
        Some(OnScreen {
            setup: setup?.clone(),
            screen: shown(&outputs),
        })
    }

    /// Whether the screen is as it was when `held` was noted, on the same setup. `None` if
    /// it cannot be read.
    fn still_shown(&self, held: &OnScreen, lid: Option<LidReading>) -> Option<Still> {
        self.backend
            .as_deref()
            .and_then(|backend| backend.query().ok())
            .map(|outputs| {
                if self.engine.fingerprint_of(&outputs, lid).as_ref() != Some(&held.setup) {
                    Still::OtherSetup
                } else if shown(&outputs) != held.screen {
                    Still::OtherLayout
                } else {
                    Still::Shown
                }
            })
    }

    /// Makes the switch-off of SPEC §7 case 12 that the pause held back, if its setup is
    /// still on screen and the screen is as it was. A trial changes the screen, so this
    /// never acts during one.
    fn gone_outputs_off_held(&mut self) {
        let lid = (self.lid)();
        if let Some(held) = self.gone_held.take()
            && self.still_shown(&held, lid) == Some(Still::Shown)
        {
            self.gone_outputs_off();
        }
    }

    /// Lets the next look at a dark screen try the rescue again.
    fn release_rescue_hold(&self) {
        self.rescue_failed.store(false, Ordering::SeqCst);
    }

    /// [`release_rescue_hold`](Self::release_rescue_hold) if an output is enabled.
    fn release_rescue_hold_if_lit(&self) {
        if let Some(backend) = self.backend.as_deref()
            && backend.query().is_ok_and(|outputs| any_enabled(&outputs))
        {
            self.release_rescue_hold();
        }
    }

    /// The trial is over and the layout before it is back (`outcome`: `reverted` or
    /// `timed_out`, the latter counting as `reverted` if a `revert` asked in time): its
    /// `trial_ended`.
    fn end_reverted(&mut self, outcome: TrialOutcome) -> Event {
        let outcome = if self.asked_back {
            TrialOutcome::Reverted
        } else {
            outcome
        };
        self.late_revert = match outcome {
            TrialOutcome::TimedOut => Some(LATE_REVERT),
            _ if self.asked_back => Some(LATE_REVERT_ASKED),
            // Taking it back began before its time was up, with nobody asking: a later `revert`
            // has nothing to be told.
            _ => None,
        };
        self.dropped = None;
        self.kept = None;
        self.revert_failed = None;
        self.revert_pending = false;
        self.early = false;
        self.previous_back = false;
        self.unread_since = None;
        Event::trial_ended(outcome)
    }

    /// The trial is over but could not be taken back, and no try will (`why`): its layout
    /// stays, unsaved (R-DMN-7). Its `trial_ended` says `revert_failed`, and until something
    /// is applied `status` and a `revert` say so too.
    fn end_unreverted(&mut self, why: String) -> Event {
        tracing::error!(%why, "the trial cannot be taken back; its layout stays");
        self.notices.unreverted(&why);
        self.revert_failed = Some(why.clone());
        self.late_revert = None;
        self.dropped = None;
        self.kept = None;
        self.revert_pending = false;
        self.early = false;
        self.previous_back = false;
        self.unread_since = None;
        Event::TrialEnded {
            outcome: TrialOutcome::RevertFailed,
            message: Some(why),
        }
    }

    /// After taking back a trial failed with the display still reachable (a `revert`, the
    /// timer, a late `confirm`; `back` is the outcome had it worked): the `trial_ended` to
    /// send, if the trial is over. A lost connection leaves the revert pending, with no
    /// event: [`Applies::run`] marks it. After a failed rollback the engine ran the recovery
    /// on the trial's record at once, which may have brought the layout before back, or may
    /// leave the revert pending as a recovery on reconnecting would. Any other failure left
    /// the trial's layout on screen (the record is gone): the trial ends unreverted.
    fn take_back_failed(&mut self, error: &EngineError, back: TrialOutcome) -> Option<Event> {
        let recovered = match error {
            EngineError::Apply {
                error: ApplyError::RollbackFailed { .. },
                recovery: Some(recovered),
                ..
            } => Some(self.trial_back(recovered)),
            _ => None,
        };
        // Judged first, so a layout before that came back before the connection went is
        // remembered for the try that follows.
        if connection_lost(error) {
            // The layout before may have failed, and its record gone, before the
            // connection did.
            if let EngineError::Apply {
                error,
                record_problem,
                ..
            } = error
            {
                self.note_dropped(error, record_problem.as_ref());
            }
            return None;
        }
        if let Some(recovered) = recovered {
            return match recovered {
                Ok(()) => Some(self.end_reverted(back)),
                Err(NotBack::Transient(why)) => {
                    tracing::error!(%why, "the trial could not be taken back; trying again");
                    self.revert_pending = true;
                    self.backend = None;
                    None
                }
                Err(NotBack::Permanent(why)) => Some(self.end_unreverted(why)),
            };
        }
        Some(self.end_unreverted(format!(
            "the layout before it could not be applied again: {}",
            error_message(error)
        )))
    }

    /// Takes back the unconfirmed trial of a daemon that is stopping: a running one, or one
    /// whose revert is pending. There is no later try, so a connection found lost is
    /// replaced once, at once; the recovery on the new one takes the trial back from its
    /// record. The error says why the trial's layout may still be shown.
    fn take_back_at_exit(&mut self) -> Result<(), String> {
        if self.backend.is_some() && self.engine.trial_deadline().is_some() {
            let lid = (self.lid)();
            let (engine, backend) = self.parts();
            let result = engine.revert(backend, lid);
            self.check_connection(&result);
            match result {
                Ok(end) => {
                    if let TrialEnd::Reverted {
                        record_problem: Some(problem),
                        ..
                    } = end
                    {
                        tracing::warn!(%problem, "after taking back the trial");
                    }
                    return Ok(());
                }
                Err(error) => match self.take_back_failed(&error, TrialOutcome::Reverted) {
                    // The connection is gone, or the recovery has to be run again.
                    None => {}
                    Some(_) => return self.revert_failed.clone().map_or(Ok(()), Err),
                },
            }
        }
        // The engine forgot a trial whose revert it tried: this tells the recovery that a
        // trial is still to be taken back.
        self.revert_pending |= self.engine.trial_deadline().is_none();
        self.ensure_backend()?;
        self.revert_failed.clone().map_or(Ok(()), Err)
    }

    /// Whether a recovery run to take back a trial brought the layout before it back: the
    /// record said so (now or in an earlier try, which then removed the record), and no
    /// output is left dark. The error says what is in the way, and whether a later try can
    /// get past it.
    fn trial_back(
        &mut self,
        recovered: &Result<RecoveryReport, EngineError>,
    ) -> Result<(), NotBack> {
        let (report, error) = match recovered {
            Ok(report) => (report, None),
            Err(EngineError::RescueQuery { error, settled }) => (&**settled, Some(error)),
            Err(error) => return Err(NotBack::Transient(error.to_string())),
        };
        if report.record.is_some() {
            // This try read the record: the time it may stay unread starts again.
            self.unread_since = None;
        }
        if matches!(
            report.record,
            Some(RecordOutcome::PreviousShown | RecordOutcome::Reapplied(Ok(())))
        ) {
            self.previous_back = true;
        }
        // Noted before anything else can cut this try short.
        if let Some(RecordOutcome::Reapplied(Err(error))) = &report.record {
            self.note_dropped(error, report.record_problem.as_ref());
        }
        let (notes, failed) = crate::client::recovery_notes(report);
        if let Some(error) = error {
            return Err(NotBack::Transient(format!(
                "cannot check that an output is lit: {error}"
            )));
        }
        if self.previous_back {
            return if failed {
                Err(NotBack::Transient(notes.join("; ")))
            } else {
                Ok(())
            };
        }
        // The check for a dark screen ran; what it did goes with a permanent reason, and so
        // does a record that could not be removed.
        let permanent = |why: String| {
            let (rest, _) = crate::client::recovery_notes(&RecoveryReport {
                record: None,
                rescue: report.rescue.clone(),
                record_problem: report
                    .record_problem
                    .clone()
                    .filter(|problem| matches!(problem, RecordProblem::NotRemoved(_))),
            });
            let mut message = why;
            for note in rest {
                message.push_str("; ");
                message.push_str(&note);
            }
            Err(NotBack::Permanent(message))
        };
        if let Some(why) = &self.dropped {
            return permanent(why.clone());
        }
        if let (None, Some(RecordProblem::NotRead(why))) = (&report.record, &report.record_problem)
        {
            let now = self.clock.now();
            let since = *self.unread_since.get_or_insert(now);
            if now.duration_since(since) >= UNREAD_LIMIT {
                return permanent(format!(
                    "the layout before it is unknown: its record could not be read for {} s: {why}",
                    UNREAD_LIMIT.as_secs()
                ));
            }
        }
        Err(NotBack::Transient(if notes.is_empty() {
            "the layout before it is not on screen".to_owned()
        } else {
            notes.join("; ")
        }))
    }

    /// Applying the layout before again failed with `error`. In a known state the engine
    /// then dropped the record (or could not, as what is there is no file; `problem`):
    /// [`dropped`](Self::dropped) says so.
    fn note_dropped(&mut self, error: &ApplyError, problem: Option<&RecordProblem>) {
        if !crabrandr_core::recovery::keeps_record(error)
            && (problem.is_none() || !self.engine.record_path().is_file())
        {
            self.dropped = Some(format!(
                "the layout before it could not be applied again: {error}"
            ));
        }
    }

    /// Something may have been applied since the last trial (`result` of an apply): a late
    /// `revert` has nothing to say about that trial any more. An apply refused before
    /// anything changed, or rolled back, leaves the screen as it was, and the trial's state
    /// with it.
    fn forget_last_trial<T>(&mut self, result: &Result<T, EngineError>) {
        let changed = match result {
            Ok(_) | Err(EngineError::Save(_)) => true,
            Err(EngineError::Apply { error, .. }) => !matches!(
                error,
                ApplyError::NoEnabledOutput
                    | ApplyError::Rejected { .. }
                    | ApplyError::StepFailed { .. }
                    | ApplyError::Backend(BackendError::Request(_))
            ),
            Err(_) => false,
        };
        if changed {
            self.late_revert = None;
            self.revert_failed = None;
        }
    }

    /// The engine and the connection, after [`ensure_backend`](Self::ensure_backend).
    /// Notes the setup of an apply the user asked for, so that its restore runs even
    /// while paused (R-DMN-5).
    fn place_asked_apply(&mut self) {
        if !self.link.unplaced() {
            return;
        }
        let lid = (self.lid)();
        let setup = self
            .backend
            .as_deref()
            .and_then(|backend| self.engine.setup_fingerprint(backend, lid));
        self.link.applied_on(setup);
    }

    fn parts(&mut self) -> (&mut Engine, &mut dyn DisplayBackend) {
        let backend = self
            .backend
            .as_deref_mut()
            .expect("ensure_backend connected");
        (&mut self.engine, backend)
    }

    /// Drops a backend whose connection an engine call reported lost.
    fn check_connection<T>(&mut self, result: &Result<T, EngineError>) {
        if let Err(error) = result
            && connection_lost(error)
        {
            tracing::warn!(%error, "the connection to the display is lost");
            self.backend = None;
        }
    }
}

/// What the daemon remembers of a trial until it is over.
struct KeptTrial {
    /// The record the engine wrote for it.
    record: ApplyRecord,
    deadline: Instant,
}

/// Why a recovery run to take back a trial did not bring the layout before it back.
enum NotBack {
    /// A later try may: the revert stays pending.
    Transient(String),
    /// No later try can: nothing tells the layout before any more.
    Permanent(String),
}

/// Whether a recovery settled a record: read it and acted on what it said (the screen may
/// have changed), whether or not the check for a dark screen could run after.
fn settled_record(recovered: &Result<RecoveryReport, EngineError>) -> bool {
    let report = match recovered {
        Ok(report) => report,
        Err(EngineError::RescueQuery { settled, .. }) => settled,
        Err(_) => return false,
    };
    matches!(
        report.record,
        Some(
            RecordOutcome::TargetShown | RecordOutcome::PreviousShown | RecordOutcome::Reapplied(_)
        )
    )
}

/// Whether the error says the backend is finished.
pub(super) fn connection_lost(error: &EngineError) -> bool {
    let lost = |error: &BackendError| matches!(error, BackendError::ConnectionLost(_));
    match error {
        EngineError::Query(error) | EngineError::RescueQuery { error, .. } => lost(error),
        EngineError::Apply {
            error, recovery, ..
        } => {
            matches!(error, ApplyError::Backend(error) if lost(error))
                || recovery
                    .as_deref()
                    .is_some_and(|recovery| recovery.as_ref().is_err_and(connection_lost))
        }
        _ => false,
    }
}

fn log_recovery(result: &Result<RecoveryReport, EngineError>) {
    match result {
        Ok(report) if *report == RecoveryReport::default() => {}
        Ok(report) => tracing::warn!(?report, "recovered the screen"),
        Err(error) => tracing::error!(%error, "recovery failed"),
    }
}

/// Why an apply the daemon started by itself ([`Applies::apply_automatic`]) did not happen
/// or failed.
#[derive(Debug, thiserror::Error)]
pub enum AutoApplyError {
    /// The display cannot be reached; the message says why.
    #[error("{0}")]
    NoDisplay(String),
    /// [`EngineError::NotStarted`] while paused, [`EngineError::TrialInProgress`] during a
    /// trial, or what made the apply fail.
    #[error(transparent)]
    Engine(EngineError),
    /// No other try ([`Automatic::Again`]): a client asked for an apply since the last one.
    #[error("not tried again: another apply was asked for")]
    Asked,
    /// No other try: the layout on screen changed since the last one, on the same setup.
    #[error("not tried again: what is on screen changed")]
    ScreenChanged,
    /// No try now: the setup is another one than at the last one.
    #[error("not tried now: the setup changed")]
    SetupChanged,
    /// No other try: what is on screen could not be read.
    #[error("not tried again: what is on screen could not be read")]
    ScreenUnknown,
}

/// What an apply the daemon starts by itself applies ([`Applies::apply_automatic`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Automatic {
    /// The profile that matches the setup on screen, or the preset for an unknown setup
    /// (R-DMN-2), unless the setup's fingerprint is one of
    /// `unchanged_from`: see [`Engine::apply_matching_gated`]. Never saved.
    ///
    /// With `note_screen` the layout on screen after the look is taken as the one the
    /// daemon knows whatever the setup, so it is never saved as made outside the daemon:
    /// for a look after a monitor came or went (what the plug left on screen is not the
    /// user's layout, SPEC §7 case 10), at start and on resume.
    Matching {
        unchanged_from: Vec<Fingerprint>,
        note_screen: bool,
        /// The apply still to be tried again. Nothing is applied to its setup now: its next
        /// try comes when it is due. With `note_screen` the answer holds it as
        /// [`AutoApplied::again`], with what is on screen now: a monitor that went and came
        /// back may have changed that, or be on another connector.
        pending: Option<Box<Again>>,
    },
    /// Another try of a [`Matching`](Self::Matching) that failed (R-DMN-1), unless a client
    /// asked for an apply since, or the setup or the layout on screen changed.
    Again(Box<Again>),
    /// A layout given by the caller.
    Layout { source: LayoutSource, save: bool },
}

/// An automatic apply that failed because the display could not carry it out, and left the
/// layout before on screen: it may be tried again. Nobody was told that it failed yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Again {
    /// The setup and what the failed try left on screen; `None` if that could not be read:
    /// then there is no other try.
    screen: Option<OnScreen>,
    /// The worker's `begun` at the failed try.
    begun: u64,
    seen: SeenSetup,
    /// The profile of the setup asked for a mode that is not offered, which was told, and it
    /// is the preset in its place that failed.
    unavailable: bool,
    error: ApplyError,
    record_problem: Option<RecordProblem>,
}

impl Again {
    /// Whether another try is possible at all.
    pub(super) fn possible(&self) -> bool {
        self.screen.is_some()
    }

    pub(super) fn setup(&self) -> &Fingerprint {
        &self.seen.fingerprint
    }

    /// Why the last try failed.
    pub(super) fn error(&self) -> &ApplyError {
        &self.error
    }
}

/// What [`Applies::apply_automatic`] found and did.
#[derive(Debug)]
pub struct AutoApplied {
    /// The fingerprint of the setup it looked at; `None` if it did not get that far.
    pub setup: Option<Fingerprint>,
    /// The profile of the setup asks for a mode that is not offered, and `result` is what
    /// the setup got instead (SPEC §7 case 5).
    pub unavailable: bool,
    /// The apply failed in a way that another try may get past. The failure was not told:
    /// the caller tries again ([`Automatic::Again`]) or has it told
    /// ([`Applies::tell_failed`]). After [`Matched::SameSetup`], the pending apply of the look
    /// ([`Automatic::Matching`]).
    pub again: Option<Again>,
    pub result: Result<Matched, AutoApplyError>,
}

impl AutoApplied {
    /// Nothing was looked at or applied.
    fn nothing(why: AutoApplyError) -> Self {
        Self {
            setup: None,
            unavailable: false,
            again: None,
            result: Err(why),
        }
    }
}

/// The running trial as the daemon tracks it beside the engine.
#[derive(Default)]
struct TrialSlot {
    /// The deadline of the trial the slot follows; `None` when none runs.
    deadline: Option<Instant>,
    /// The worker's `revert_pending`, readable without waiting for the engine.
    revert_pending: bool,
    /// The worker's `revert_failed`, likewise.
    revert_failed: Option<String>,
    /// The worker's `asked_back`, likewise.
    asked_back: bool,
    timer: Option<AbortHandle>,
}

/// What an engine call led to: the answer, if a client waits for one, and the events.
struct Outcome {
    response: Option<Response>,
    events: Vec<Event>,
}

impl Outcome {
    fn answer(response: Response) -> Self {
        Self {
            response: Some(response),
            events: Vec::new(),
        }
    }

    fn answer_none() -> Self {
        Self {
            response: None,
            events: Vec::new(),
        }
    }

    fn with(mut self, event: Event) -> Self {
        self.events.push(event);
        self
    }
}

/// One engine call that runs or waits for the engine, counted until dropped.
struct Queued(Arc<AtomicUsize>);

impl Queued {
    fn enter(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count.clone())
    }
}

impl Drop for Queued {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The daemon's apply path. Cloning gives another handle to the same engine.
#[derive(Clone)]
pub struct Applies {
    /// Setups an apply the user asked for put a layout on, for the match-and-apply loop
    /// (R-DMN-2).
    laid_out: Arc<Mutex<Vec<Fingerprint>>>,
    worker: Arc<AsyncMutex<Worker>>,
    /// How many applies and trials clients asked for so far, those still waiting for the
    /// engine included.
    asked: Arc<AtomicU64>,
    trial: Arc<Mutex<TrialSlot>>,
    events: Events,
    pause: PauseState,
    /// What [`setup`](Self::setup) answers.
    setup: Arc<Mutex<Option<SetupStatus>>>,
    /// Set by [`stop`](Self::stop): no further engine call starts.
    stopping: Arc<AtomicBool>,
    /// The revert of [`stop`](Self::stop) is under way.
    reverting: Arc<AtomicBool>,
    link: WmLink,
    /// The worker's `rescue_failed`.
    rescue_failed: Arc<AtomicBool>,
    /// The engine calls that run or wait for the engine, for [`apply_bound`](Self::apply_bound).
    queued: Arc<AtomicUsize>,
    /// The hooks the engine was built with, and where it reads profiles from, likewise.
    hooks: Arc<HooksConfig>,
    store_root: Arc<Path>,
    /// `on_unknown_setup = "chooser"`.
    chooser_wanted: bool,
    /// The worker has waited [`LOCK_GRACE`] for another process to let go of the apply
    /// lock, and waits on.
    held_up: watch::Sender<bool>,
}

impl Applies {
    /// Builds the engine, connects to the display and runs the recovery (SPEC §7 case 11),
    /// whether the daemon is paused or not. A display that cannot be reached is logged; the
    /// daemon serves all the same. Must run inside the tokio runtime.
    pub async fn start(config: DisplayConfig, events: Events, pause: PauseState) -> Self {
        let applies = Self::new(config, events, pause);
        applies.reconnect().await;
        applies
    }

    /// [`start`](Self::start) without connecting yet, so the daemon holds the handle it
    /// needs to [`stop`](Self::stop) while the first connection and recovery run.
    pub(super) fn new(config: DisplayConfig, events: Events, pause: PauseState) -> Self {
        let clock = RuntimeClock::new();
        let link = WmLink::new(pause.clone());
        let hooks = Arc::new(config.hooks.clone());
        let store_root = Arc::from(config.store_root.as_path());
        let chooser_wanted =
            config.settings.on_unknown_setup == crabrandr_core::config::OnUnknownSetup::Chooser;
        let held_up = watch::Sender::new(false);
        let worker = Worker {
            held_up: held_up.clone(),
            state_dir: config.state_dir.clone(),
            apply_lock: None,
            engine: Engine::configured(
                config.store_root,
                config.state_dir,
                config.settings,
                Box::new(clock.clone()),
                &config.hooks,
                Box::new(Touching {
                    runner: config.runner,
                    link: link.clone(),
                }),
            ),
            backend: None,
            connect: config.connect,
            lid: config.lid,
            clock,
            trial_fingerprint: None,
            revert_pending: false,
            early: false,
            late_revert: None,
            kept: None,
            dropped: None,
            asked_back: false,
            previous_back: false,
            revert_failed: None,
            unread_since: None,
            rescue_failed: Arc::default(),
            events: Vec::new(),
            link: link.clone(),
            notices: config.notices,
            known: None,
            gone_held: None,
            begun: 0,
        };
        Self {
            rescue_failed: worker.rescue_failed.clone(),
            worker: Arc::new(AsyncMutex::new(worker)),
            asked: Arc::default(),
            trial: Arc::default(),
            events,
            pause,
            setup: Arc::default(),
            link,
            stopping: Arc::default(),
            reverting: Arc::default(),
            queued: Arc::default(),
            hooks,
            store_root,
            chooser_wanted,
            held_up,
            laid_out: Arc::default(),
        }
    }

    /// The display reported a change. After a failed rescue: an output lit by hand may be
    /// off again by the time the changes settle, so it is looked for at each of them. The
    /// changes of the rescue's own rollback find the screen dark and release nothing.
    pub(super) async fn display_changed(&self) {
        if !self.rescue_failed.load(Ordering::SeqCst) {
            return;
        }
        self.run(|worker| {
            worker.release_rescue_hold_if_lit();
            ((), Outcome::answer_none())
        })
        .await;
    }

    /// Whether the configuration asks for the chooser (R-DMN-2).
    pub(super) fn chooser_wanted(&self) -> bool {
        self.chooser_wanted
    }

    /// The setups that got a layout through `apply` or a confirmed trial since the last
    /// call.
    pub(super) fn take_laid_out(&self) -> Vec<Fingerprint> {
        std::mem::take(&mut self.laid_out.lock().unwrap())
    }

    /// Starts no further engine call, waits for the one under way, what follows it on the
    /// runtime included, and then takes back a trial that is still unconfirmed (R-DMN-8),
    /// all within `wait`. `false` when that was not enough: the call under way, or the
    /// revert, still runs on the blocking pool, and only the end of the process stops it.
    /// The engine keeps the trial's record until the layout before it is back, so a revert
    /// cut short that way is finished by the next start.
    pub(super) async fn stop(&self, wait: Duration) -> bool {
        self.stop_keeping(wait, revert_margin(wait)).await
    }

    /// Whether the revert [`stop`](Self::stop) started is what has not finished.
    pub(super) fn revert_running(&self) -> bool {
        self.reverting.load(Ordering::SeqCst)
    }

    /// [`stop`](Self::stop) that starts no revert when less than `margin` of `wait` is left
    /// once the apply under way is over: the trial's record is kept for the next start.
    async fn stop_keeping(&self, wait: Duration, margin: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        self.stopping.store(true, Ordering::SeqCst);
        if self.worker.try_lock().is_err() {
            tracing::info!(
                ?wait,
                "waiting for the running apply to finish before exiting"
            );
        }
        let stopped = async {
            // The mutex is fair: those queued before this get the engine first, and give
            // it up at once ([`run`](Self::run)).
            let mut worker = self.worker.clone().lock_owned().await;
            // A trial that was confirmed or has ended leaves neither.
            if worker.engine.trial_deadline().is_none() && !worker.revert_pending {
                return;
            }
            if deadline.saturating_duration_since(tokio::time::Instant::now()) < margin {
                // Not started, so the exit cannot cut it between two requests.
                if worker.engine.record_path().exists() {
                    tracing::warn!(
                        "too little time is left to take the trial back; its record is kept \
                         and the next start takes it back"
                    );
                } else {
                    tracing::warn!(
                        "too little time is left to take the trial back and no record of it \
                         is kept; its layout may stay"
                    );
                }
                return;
            }
            tracing::info!("taking back the unconfirmed trial before exiting");
            worker.clock.stamp();
            self.reverting.store(true, Ordering::SeqCst);
            let (worker, taken_back) = tokio::task::spawn_blocking(move || {
                let taken_back = worker.take_back_at_exit();
                (worker, taken_back)
            })
            .await
            .expect("the engine panicked");
            self.reverting.store(false, Ordering::SeqCst);
            // No event: every client is gone by now. What is said follows from why the
            // revert failed, not from what is on disk.
            if let Err(why) = taken_back {
                if worker.revert_failed.is_some() {
                    // No try can take it back: the revert ended with the display there.
                    tracing::warn!(%why, "the trial could not be taken back; its layout stays");
                } else if worker.engine.record_path().exists() {
                    tracing::warn!(
                        %why,
                        "the trial could not be taken back; its record is kept and the next \
                         start takes it back"
                    );
                } else {
                    tracing::warn!(
                        %why,
                        "the trial could not be taken back and no record of it is kept; its \
                         layout may stay"
                    );
                }
            }
        };
        tokio::time::timeout(wait, stopped).await.is_ok()
    }

    /// Changes as [`is_held_up`](Self::is_held_up) does.
    pub(super) fn held_up(&self) -> watch::Receiver<bool> {
        self.held_up.subscribe()
    }

    /// Whether the daemon has been waiting a while for another process's apply or trial to
    /// end before it can do anything.
    pub(super) fn is_held_up(&self) -> bool {
        *self.held_up.borrow()
    }

    /// Connects to the display if there is no connection, running the recovery first.
    /// Returns whether there is a connection now.
    pub async fn reconnect(&self) -> bool {
        let stopping = self.stopping.clone();
        let (connected, _) = self
            .run(move |worker| {
                // Under the engine's mutex, so that a stop that comes meanwhile waits for
                // this as for any engine call, and finds it running.
                if !worker.take_apply_lock(&stopping) {
                    return (false, Outcome::answer_none());
                }
                match worker.ensure_backend() {
                    Ok(()) => (true, Outcome::answer_none()),
                    Err(error) => {
                        tracing::error!(
                            %error,
                            "no display; requests to apply fail until it is back"
                        );
                        (false, Outcome::answer_none())
                    }
                }
            })
            .await;
        connected
    }

    /// The longest a request to apply that arrives now may take to be answered (R-DMN-7):
    /// every engine call ahead of it, its own, and one that may get in first (an apply of
    /// the daemon's own, say), each the longest its hooks may run ([`hook_wait`], both
    /// phases, with the hooks this daemon runs) plus [`PAUSE_WAIT`] for the rest. Does
    /// not wait for the engine.
    pub async fn apply_bound(&self) -> Duration {
        let calls = self.queued.load(Ordering::SeqCst).saturating_add(2);
        let (hooks, store_root) = (self.hooks.clone(), self.store_root.clone());
        let hooks = tokio::task::spawn_blocking(move || hook_wait(&hooks, &store_root))
            .await
            .expect("reading the profiles panicked");
        hooks
            .saturating_add(PAUSE_WAIT)
            .saturating_mul(u32::try_from(calls).unwrap_or(u32::MAX))
    }

    /// Whether a trial is waiting for `confirm` or `revert`, or for the display to be
    /// taken back ([`revert_pending`](Self::revert_pending)).
    pub fn trial_running(&self) -> bool {
        let slot = self.trial.lock().unwrap();
        slot.deadline.is_some() || slot.revert_pending
    }

    /// Whether the daemon is paused: it applies nothing by itself (R-DMN-5).
    pub fn paused(&self) -> bool {
        self.pause.is_paused()
    }

    /// What a resume left to do; see [`PauseState::take_resumed`].
    pub fn take_resumed(&self) -> Option<Resumed> {
        self.pause.take_resumed()
    }

    /// Whether the revert now pending or failed is one a `revert` asked for before the
    /// trial's deadline.
    pub fn revert_asked(&self) -> bool {
        let slot = self.trial.lock().unwrap();
        slot.asked_back && (slot.revert_pending || slot.revert_failed.is_some())
    }

    /// Whether a trial is to be taken back and its revert waits for the display.
    pub fn revert_pending(&self) -> bool {
        self.trial.lock().unwrap().revert_pending
    }

    /// Why the last trial could not be taken back and never will be, while nothing was
    /// applied since: its layout is still shown.
    pub fn revert_failed(&self) -> Option<String> {
        self.trial.lock().unwrap().revert_failed.clone()
    }

    /// `apply`. Carried out while the daemon is paused: pause stops only what the daemon
    /// does by itself.
    pub async fn apply(&self, id: u64, params: ApplyParams) -> Response {
        let source = match layout_source(id, params.target) {
            Ok(source) => source,
            Err(response) => return response,
        };
        let profile = profile_of(&source);
        let pause = self.pause.clone();
        let kept = self.setup.clone();
        let laid_out = self.laid_out.clone();
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.request(id, move |worker| {
            worker.begun += 1;
            if let Err(error) = worker.ensure_backend() {
                return Outcome::answer(no_display(id, error));
            }
            let lid = (worker.lid)();
            let (engine, backend) = worker.parts();
            let request = ApplyRequest {
                source,
                save: params.save,
                lid,
                expect: None,
            };
            let result = engine.apply(backend, &request);
            // It lit an output, which may be off again before anything looks.
            if matches!(result, Ok(_) | Err(EngineError::Save(_))) {
                worker.release_rescue_hold();
            }
            worker.forget_last_trial(&result);
            worker.check_connection(&result);
            let applied = Event::Applied {
                by: Actor::Client,
                profile,
            };
            // The user's own layout: while paused, resuming applies nothing over it.
            match &result {
                Ok(done) => pause.chosen(Some(&done.fingerprint.to_string())),
                Err(EngineError::Save(_)) => pause.chosen(None),
                Err(_) => {}
            }
            // Shown, saved or not: that setup got a layout (R-DMN-2).
            let shown_on = match &result {
                Ok(done) => Some(done.fingerprint.clone()),
                Err(EngineError::Save(_)) => worker
                    .backend
                    .as_deref()
                    .and_then(|backend| worker.engine.setup_fingerprint(backend, lid)),
                Err(_) => None,
            };
            if let Some(setup) = &shown_on {
                worker.notices.laid_out(&setup.to_string());
            }
            laid_out.lock().unwrap().extend(shown_on);
            if let Ok(done) = &result {
                let (engine, _) = worker.parts();
                follow_choice(&kept, engine, &done.fingerprint);
            }
            match result {
                Ok(done) => Outcome::answer(Response::ok(
                    id,
                    &apply_result(&done.saved, done.fingerprint.to_string(), &done.problems),
                ))
                .with(applied),
                Err(EngineError::Save(error)) => Outcome::answer(Response::error(
                    Some(id),
                    ErrorCode::Internal,
                    format!("the layout was applied but not saved: {error}"),
                ))
                .with(applied),
                Err(error) => failed(id, &error),
            }
        })
        .await
    }

    /// An apply the daemon starts by itself: the seam for the match-and-apply loop.
    /// It takes a permit from the pause state through the engine's gate, so while paused it
    /// applies nothing and returns [`EngineError::NotStarted`]; the permit is held from right
    /// before the layout is applied until it is applied and saved, never during a hook. A
    /// look at the setup ([`Automatic::Matching`]) checks the pause before the `pre_apply`
    /// hooks too, so while paused they do not run for it. During a trial it is refused with
    /// [`EngineError::TrialInProgress`].
    ///
    /// Publishes `applied` (by `daemon`) or `apply_failed`. A refusal, an apply that was not
    /// needed ([`Matched`] other than `Applied`), or a look that failed before any apply
    /// started (the display or the profiles could not be read) publishes nothing; the last
    /// is logged. A look keeps the setup it saw for `status` ([`setup`](Self::setup)) and
    /// publishes `setup_changed` first when its fingerprint is not the one kept before.
    ///
    /// A look whose apply fails with a [retryable](ApplyError::is_retryable) error publishes
    /// and notifies nothing about that: it answers [`AutoApplied::again`], and restores of
    /// the window manager's state are held back until the caller lets them go
    /// ([`WmLink::hold_restore`]).
    pub async fn apply_automatic(&self, what: Automatic) -> AutoApplied {
        let pause = self.pause.clone();
        let kept = self.setup.clone();
        let asked = self.asked.clone();
        let named = match &what {
            Automatic::Layout { source, .. } => profile_of(source),
            Automatic::Matching { .. } | Automatic::Again(_) => None,
        };
        let (result, _) = self
            .run(move |worker| {
                if let Err(error) = worker.ensure_backend() {
                    tracing::warn!(%error, "not applying");
                    return (
                        AutoApplied::nothing(AutoApplyError::NoDisplay(error)),
                        Outcome::answer_none(),
                    );
                }
                let lid = (worker.lid)();
                if let Automatic::Again(again) = &what {
                    let stop = if asked.load(Ordering::SeqCst) != again.begun {
                        Some(AutoApplyError::Asked)
                    } else {
                        let screen = again.screen.as_ref();
                        match screen.and_then(|screen| worker.still_shown(screen, lid)) {
                            Some(Still::Shown) => None,
                            Some(Still::OtherSetup) => Some(AutoApplyError::SetupChanged),
                            Some(Still::OtherLayout) => Some(AutoApplyError::ScreenChanged),
                            None => Some(AutoApplyError::ScreenUnknown),
                        }
                    };
                    if let Some(stop) = stop {
                        return (AutoApplied::nothing(stop), Outcome::answer_none());
                    }
                }
                let _automatic = worker.link.automatically();
                let (engine, backend) = worker.parts();
                let looked = !matches!(what, Automatic::Layout { .. });
                // Told by an earlier try that the profile gave way to the preset.
                let told_unavailable =
                    matches!(&what, Automatic::Again(again) if again.unavailable);
                let note_screen = matches!(
                    what,
                    Automatic::Matching {
                        note_screen: true,
                        ..
                    }
                );
                let mut still_pending = None;
                let attempt = match what {
                    Automatic::Matching {
                        mut unchanged_from,
                        pending,
                        ..
                    } => {
                        unchanged_from.extend(pending.iter().map(|again| again.setup().clone()));
                        still_pending = pending;
                        engine.apply_matching_gated(
                            backend,
                            lid,
                            &unchanged_from,
                            || pause.is_paused(),
                            || pause.permit(),
                        )
                    }
                    Automatic::Again(again) => engine.retry_matching_gated(
                        backend,
                        lid,
                        again.setup(),
                        || pause.is_paused(),
                        || pause.permit(),
                    ),
                    Automatic::Layout { source, save } => {
                        let request = ApplyRequest {
                            source,
                            save,
                            lid,
                            expect: None,
                        };
                        let result = engine.apply_gated(backend, &request, || pause.permit());
                        MatchAttempt {
                            setup: None,
                            unavailable: None,
                            started: !matches!(
                                result,
                                Err(EngineError::NotStarted | EngineError::TrialInProgress)
                            ),
                            result: result.map(|applied| Matched::Applied {
                                profile: named.clone(),
                                applied,
                            }),
                        }
                    }
                };
                let retryable = match &attempt.result {
                    Err(EngineError::Apply {
                        error,
                        record_problem,
                        ..
                    }) if looked && error.is_retryable() => {
                        Some((error.clone(), record_problem.clone()))
                    }
                    _ => None,
                };
                if retryable.is_some() {
                    worker.notices.attempted_first(&attempt);
                } else {
                    worker.notices.attempted(&attempt, named.as_deref());
                }
                let fingerprint =
                    attempt
                        .fingerprint()
                        .cloned()
                        .or_else(|| match &attempt.result {
                            Ok(Matched::Applied { applied, .. }) => {
                                Some(applied.fingerprint.clone())
                            }
                            _ => None,
                        });
                let MatchAttempt {
                    setup,
                    unavailable,
                    started,
                    result,
                } = attempt;
                worker.check_connection(&result);
                // By the fingerprint, not by how the look came about: a monitor replugged
                // or a reconnect may show the same setup. In doubt it is the same one.
                let setup_unchanged = setup.as_ref().is_none_or(|setup| {
                    kept.lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|kept| kept.fingerprint == setup.fingerprint.to_string())
                });
                worker.rescue_after_look(
                    looked,
                    setup_unchanged,
                    setup.as_ref().map(|setup| &setup.fingerprint),
                    pause.is_paused(),
                    &result,
                    lid,
                );
                // After the checks above, which may have changed the screen.
                let again = retryable
                    .zip(setup.clone())
                    .map(|((error, record_problem), seen)| Again {
                        screen: worker.on_screen(Some(&seen.fingerprint)),
                        begun: worker.begun,
                        seen,
                        unavailable: unavailable.is_some(),
                        error,
                        record_problem,
                    })
                    .or_else(|| {
                        let pending = still_pending.filter(|pending| {
                            note_screen
                                && matches!(result, Ok(Matched::SameSetup))
                                && fingerprint.as_ref() == Some(pending.setup())
                        })?;
                        Some(Again {
                            screen: worker.on_screen(fingerprint.as_ref()),
                            ..*pending
                        })
                    });
                if again.is_some() {
                    worker.link.hold_restore(true);
                }
                // Only an apply may have changed the screen.
                if !matches!(&result, Ok(matched) if !matches!(matched, Matched::Applied { .. })) {
                    worker.forget_last_trial(&result);
                }
                if looked {
                    worker.note_after_look(
                        setup.as_ref().map(|setup| &setup.fingerprint),
                        note_screen,
                        pause.is_paused(),
                    );
                }
                if let Some(setup) = setup.as_ref().filter(|_| looked) {
                    let end = match &result {
                        Err(EngineError::NotStarted) => LookEnd::Refused,
                        Ok(
                            Matched::AlreadyShown { .. }
                            | Matched::PresetShown { .. }
                            | Matched::Unknown { .. },
                        ) => LookEnd::Settled,
                        _ => LookEnd::Other,
                    };
                    pause.looked(&setup.fingerprint.to_string(), end);
                }
                let mut outcome = Outcome::answer_none();
                if let Some(setup) = setup.filter(|_| looked) {
                    let status = setup_status(setup);
                    let mut kept = kept.lock().unwrap();
                    let changed = kept
                        .as_ref()
                        .is_none_or(|kept| kept.fingerprint != status.fingerprint);
                    if changed {
                        outcome = outcome.with(Event::SetupChanged {
                            setup: status.clone(),
                        });
                    }
                    *kept = Some(status);
                }
                if let Some(error) = unavailable.as_ref().filter(|_| !told_unavailable) {
                    let message = error_message(error);
                    tracing::warn!(%message, "the profile of the setup cannot be applied");
                    outcome.events.extend(failed(0, error).events);
                }
                let applied = |profile: Option<String>| Event::Applied {
                    by: Actor::Daemon,
                    profile,
                };
                let outcome = match &result {
                    Ok(Matched::Applied { profile, .. }) => outcome.with(applied(profile.clone())),
                    Ok(_) => outcome,
                    Err(EngineError::Save(error)) => {
                        tracing::error!(%error, "the layout was applied but not saved");
                        outcome.with(applied(named))
                    }
                    Err(EngineError::NotStarted) => {
                        tracing::info!("paused: not applying");
                        outcome
                    }
                    Err(EngineError::TrialInProgress) => outcome,
                    // Told after the last try.
                    Err(_) if again.is_some() => outcome,
                    Err(error) if !started => {
                        let message = error_message(error);
                        tracing::warn!(%message, "cannot look at the setup; nothing applied");
                        outcome
                    }
                    Err(error) => {
                        let mut events = outcome.events;
                        events.extend(failed(0, error).events);
                        Outcome {
                            response: None,
                            events,
                        }
                    }
                };
                let attempt = AutoApplied {
                    unavailable: unavailable.is_some(),
                    setup: fingerprint,
                    again,
                    result: result.map_err(AutoApplyError::Engine),
                };
                (attempt, outcome)
            })
            .await;
        result
    }

    /// Tells that an automatic apply failed for good: the desktop notification and the
    /// `apply_failed` event of a failed look, which [`apply_automatic`](Self::apply_automatic)
    /// left out. `false`, telling nobody, if a client has given the setup a layout since.
    pub(super) async fn tell_failed(&self, again: Again) -> bool {
        let laid_out = self.laid_out.clone();
        let (told, _) = self
            .run(move |worker| {
                if laid_out.lock().unwrap().contains(again.setup()) {
                    return (false, Outcome::answer_none());
                }
                let mut seen = again.seen;
                if again.unavailable {
                    // It is the preset that failed.
                    seen.profile = None;
                }
                let error = EngineError::Apply {
                    error: again.error,
                    recovery: None,
                    record_problem: again.record_problem,
                };
                let mut outcome = failed(0, &error);
                outcome.response = None;
                worker.notices.attempted(
                    &MatchAttempt {
                        unavailable: None,
                        setup: Some(seen),
                        started: true,
                        result: Err(error),
                    },
                    None,
                );
                (true, outcome)
            })
            .await;
        told
    }

    /// Whether a client asked for an apply or a trial since the try `again` is about.
    pub(super) fn asked_since(&self, again: &Again) -> bool {
        self.asked.load(Ordering::SeqCst) != again.begun
    }

    /// Whether the layout on screen was made outside the daemon (SPEC §7 case 10): it
    /// differs from the one the daemon knows, on the same setup. That layout, for
    /// [`save_external`](Self::save_external) once it has stayed; `None` otherwise. Never
    /// one while a trial runs or its revert is pending. A change seen while paused
    /// (`seen_paused`, or paused now) is taken as known instead, per
    /// [`SAVE_WHILE_PAUSED`](autosave::SAVE_WHILE_PAUSED). Changes nothing on screen and
    /// connects to nothing.
    pub(crate) async fn external_candidate(&self, seen_paused: bool) -> Option<Screen> {
        let pause = self.pause.clone();
        let (candidate, _) = self
            .run(move |worker| {
                let paused = seen_paused || pause.is_paused();
                (worker.external_candidate(paused), Outcome::answer_none())
            })
            .await;
        candidate
    }

    /// On `resume`: takes the layout on screen as the one the daemon knows, unless
    /// [`SAVE_WHILE_PAUSED`](autosave::SAVE_WHILE_PAUSED). A change made while paused may
    /// be read only after the resume (the loop was busy, or had not polled yet); it came
    /// while paused all the same, so it is never saved.
    /// `owed`: the resume owes a look, which then makes the switch-off held back by the
    /// pause (SPEC §7 case 12); otherwise it is made here, unless its setup is one of
    /// `users`, which the user paused on or applied a layout to.
    pub(crate) async fn note_resumed(&self, owed: bool, users: Vec<String>) {
        let pause = self.pause.clone();
        self.run(move |worker| {
            // Paused again meanwhile: held back until the next `resume`.
            if worker
                .gone_held
                .as_ref()
                .is_some_and(|held| users.contains(&held.setup.to_string()))
            {
                worker.gone_held = None;
            }
            if !owed && !pause.is_paused() {
                worker.gone_outputs_off_held();
            }
            if !autosave::SAVE_WHILE_PAUSED {
                worker.note_screen();
            }
            ((), Outcome::answer_none())
        })
        .await;
    }

    /// Saves `candidate`, a layout made outside the daemon, as the profile of its setup
    /// (R-PROF-7), if it is still on screen and the daemon still does not know it. See
    /// [`autosave`] for what is never saved.
    pub(crate) async fn save_external(&self, candidate: Screen) -> External {
        let pause = self.pause.clone();
        let kept = self.setup.clone();
        let (external, _) = self
            .run(move |worker| {
                let external = worker.save_external(&candidate, pause.is_paused());
                if matches!(external, External::Saved { .. })
                    && let Some(fingerprint) = worker.known.as_ref().map(Screen::fingerprint)
                {
                    let (engine, _) = worker.parts();
                    follow_choice(&kept, engine, &fingerprint);
                }
                (external, Outcome::answer_none())
            })
            .await;
        external
    }

    /// What the daemon shares with its window manager task.
    pub(super) fn wm(&self) -> &WmLink {
        &self.link
    }

    /// The profile of the setup on screen; `None` while the display cannot be reached, a
    /// trial runs or its revert is pending, or no profile matches.
    pub(super) async fn active_profile(&self) -> Option<ActiveProfile> {
        let (active, _) = self
            .run(|worker| {
                if worker.revert_pending || worker.backend.is_none() {
                    return (None, Outcome::answer_none());
                }
                let lid = (worker.lid)();
                let (engine, backend) = worker.parts();
                let result = engine.active_profile(backend, lid);
                worker.check_connection(&result);
                let active = result.unwrap_or_else(|error| {
                    tracing::debug!(%error, "cannot tell which profile is active");
                    None
                });
                (active, Outcome::answer_none())
            })
            .await;
        active
    }

    /// The fingerprint of the setup on screen now, also during a trial; `None` if it cannot
    /// be told. Changes nothing, connects to nothing and is not a look: `status` does not
    /// follow it.
    pub(super) async fn setup_on_screen(&self) -> Option<Fingerprint> {
        let (setup, _) = self
            .run(|worker| {
                let lid = (worker.lid)();
                let setup = worker
                    .backend
                    .as_deref()
                    .and_then(|backend| worker.engine.setup_fingerprint(backend, lid));
                (setup, Outcome::answer_none())
            })
            .await;
        setup
    }

    /// The setup the daemon's last look at the display saw, for `status`; `None` before
    /// the first. Its `profile` is as of that look.
    pub fn setup(&self) -> Option<SetupStatus> {
        self.setup.lock().unwrap().clone()
    }

    /// Connects if there is no connection (running the recovery first, as every call
    /// does), and subscribes to the display's changes on it: for the match-and-apply loop,
    /// which subscribes before it first looks at the setup, so it misses no change. A
    /// connection the subscription finds lost is dropped, so the next try connects anew.
    pub async fn subscribe(&self) -> Result<EventReceiver, String> {
        let (result, _) = self
            .run(|worker| {
                if let Err(error) = worker.ensure_backend() {
                    return (Err(error), Outcome::answer_none());
                }
                let (_, backend) = worker.parts();
                let result = backend.subscribe();
                if let Err(BackendError::ConnectionLost(_)) = &result {
                    worker.backend = None;
                }
                (
                    result.map_err(|error| format!("cannot watch the display: {error}")),
                    Outcome::answer_none(),
                )
            })
            .await;
        result
    }

    /// `trial_apply`. Carried out while the daemon is paused, like `apply`. A timeout above
    /// [`MAX_CONFIRM_TIMEOUT_S`] is refused before anything happens.
    pub async fn trial_apply(&self, id: u64, params: TrialApplyParams) -> Response {
        if u64::from(params.timeout_secs) > MAX_CONFIRM_TIMEOUT_S {
            let message = format!(
                "timeout_secs is {}, above the limit of {MAX_CONFIRM_TIMEOUT_S} seconds",
                params.timeout_secs
            );
            return Response::error(Some(id), ErrorCode::InvalidParams, message);
        }
        let source = match layout_source(id, params.target) {
            Ok(source) => source,
            Err(response) => return response,
        };
        let expect = match params.expect.map(expected_setup).transpose() {
            Ok(expect) => expect,
            Err(message) => return Response::error(Some(id), ErrorCode::InvalidParams, message),
        };
        let timeout = Duration::from_secs(params.timeout_secs.into()).max(MIN_CONFIRM_TIMEOUT);
        let timeout_secs = u32::try_from(timeout.as_secs()).unwrap_or(u32::MAX);
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.request(id, move |worker| {
            worker.begun += 1;
            if let Err(error) = worker.ensure_backend() {
                return Outcome::answer(no_display(id, error));
            }
            let lid = (worker.lid)();
            let (engine, backend) = worker.parts();
            let request = ApplyRequest {
                source,
                save: true,
                lid,
                expect,
            };
            let result = engine.trial_apply_for(backend, &request, timeout);
            worker.forget_last_trial(&result);
            worker.check_connection(&result);
            match result {
                Ok(started) => {
                    worker.release_rescue_hold();
                    worker.trial_fingerprint = Some(started.fingerprint.to_string());
                    worker.asked_back = false;
                    worker.dropped = None;
                    let panel_modes = started
                        .panel_modes
                        .iter()
                        .map(|panel| RecordProblem::from(panel).to_string())
                        .collect();
                    worker.kept = Some(KeptTrial {
                        record: ApplyRecord {
                            kind: RecordKind::Trial,
                            previous: started.previous,
                            target: started.layout,
                        },
                        deadline: started.deadline,
                    });
                    let result = TrialApplyResult {
                        timeout_secs,
                        panel_modes,
                    };
                    Outcome::answer(Response::ok(id, &result))
                        .with(Event::TrialStarted { timeout_secs })
                }
                Err(error) => failed(id, &error),
            }
        })
        .await
    }

    /// `confirm`.
    pub async fn confirm(&self, id: u64) -> Response {
        let pause = self.pause.clone();
        let kept = self.setup.clone();
        let laid_out = self.laid_out.clone();
        self.request(id, move |worker| {
            if let Err(error) = worker.ensure_backend() {
                return Outcome::answer(no_display(id, error));
            }
            let lid = (worker.lid)();
            let (engine, backend) = worker.parts();
            let result = engine.confirm(backend, lid);
            worker.check_connection(&result);
            // A confirmed trial is the user's own layout, like an `apply`.
            if matches!(
                result,
                Ok(TrialEnd::Confirmed(..)) | Err(EngineError::Save(_))
            ) {
                pause.chosen(worker.trial_fingerprint.as_deref());
                let shown_on = worker.trial_fingerprint.as_deref().map(Fingerprint::new);
                if let Some(setup) = &shown_on {
                    worker.notices.laid_out(&setup.to_string());
                }
                laid_out.lock().unwrap().extend(shown_on);
                worker.kept = None;
            }
            match result {
                Ok(TrialEnd::Confirmed(saved, problems)) => {
                    let fingerprint = worker.trial_fingerprint.take().unwrap_or_default();
                    let (engine, _) = worker.parts();
                    follow_choice(&kept, engine, &Fingerprint::new(fingerprint.as_str()));
                    Outcome::answer(Response::ok(
                        id,
                        &apply_result(&saved, fingerprint, &problems),
                    ))
                    .with(Event::trial_ended(TrialOutcome::Confirmed))
                }
                Ok(TrialEnd::Reverted { record_problem, .. }) => {
                    let timed_out = worker.end_reverted(TrialOutcome::TimedOut);
                    let mut message = "the confirmation came at or after the deadline; \
                                       the trial was reverted"
                        .to_owned();
                    if let Some(problem) = record_problem {
                        message.push_str(&format!(" ({problem})"));
                    }
                    Outcome::answer(Response::error(Some(id), ErrorCode::InvalidState, message))
                        .with(timed_out)
                }
                Err(EngineError::Save(error)) => Outcome::answer(Response::error(
                    Some(id),
                    ErrorCode::Internal,
                    format!("the trial was confirmed but its layout not saved: {error}"),
                ))
                .with(Event::trial_ended(TrialOutcome::Confirmed)),
                // The trial ended without its revert: its layout is still shown.
                Err(EngineError::NoTrial) if worker.revert_failed.is_some() => {
                    revert_failed(id, worker.revert_failed.as_deref())
                }
                // Only taking back a late trial applies anything here.
                Err(error @ EngineError::Apply { .. }) => {
                    let ended = worker.take_back_failed(&error, TrialOutcome::TimedOut);
                    with_ended(failed(id, &error), ended)
                }
                Err(error) => failed(id, &error),
            }
        })
        .await
    }

    /// `revert`.
    pub async fn revert(&self, id: u64) -> Response {
        self.request(id, move |worker| {
            // Noted before anything can fail: the user asked in time even if the display
            // cannot be reached.
            let now = worker.clock.now();
            if worker.kept.as_ref().is_some_and(|kept| now < kept.deadline) {
                worker.asked_back = true;
            }
            let was_pending = worker.revert_pending;
            if let Err(error) = worker.ensure_backend() {
                return Outcome::answer(no_display(id, error));
            }
            let lid = (worker.lid)();
            let (engine, backend) = worker.parts();
            let result = engine.revert(backend, lid);
            worker.check_connection(&result);
            match result {
                Ok(end) => {
                    let reverted = worker.end_reverted(TrialOutcome::Reverted);
                    // This `revert` did it: another one has no trial to speak of.
                    worker.late_revert = None;
                    let warnings = match end {
                        TrialEnd::Reverted {
                            record_problem: Some(problem),
                            ..
                        } => vec![problem.to_string()],
                        _ => Vec::new(),
                    };
                    Outcome::answer(Response::ok(id, &RevertResult { warnings })).with(reverted)
                }
                // Late: the trial is back already. What the client asked for holds.
                Err(EngineError::NoTrial) if worker.late_revert.is_some() => {
                    let warnings = worker.late_revert.map(str::to_owned).into_iter().collect();
                    Outcome::answer(Response::ok(id, &RevertResult { warnings }))
                }
                // The trial ended without its revert: its layout is still shown.
                Err(EngineError::NoTrial) if worker.revert_failed.is_some() => {
                    revert_failed(id, worker.revert_failed.as_deref())
                }
                // Reaching the display for this `revert` took back the pending trial.
                Err(EngineError::NoTrial) if was_pending && !worker.revert_pending => {
                    let warnings = Vec::new();
                    Outcome::answer(Response::ok(id, &RevertResult { warnings }))
                }
                Err(error @ EngineError::Apply { .. }) => {
                    let ended = worker.take_back_failed(&error, TrialOutcome::Reverted);
                    with_ended(failed(id, &error), ended)
                }
                Err(error) => failed(id, &error),
            }
        })
        .await
    }

    /// Takes back the trial whose deadline passed: what the trial's timer runs. When the
    /// display cannot be reached, the revert is pending and retried (see the module docs).
    async fn expire(&self) {
        self.run(|worker| {
            if let Err(error) = worker.ensure_backend() {
                if worker.engine.trial_deadline().is_some() {
                    tracing::error!(
                        %error,
                        "the trial's time is up; it is taken back once the display is reachable"
                    );
                    worker.revert_pending = true;
                }
                return ((), Outcome::answer_none());
            }
            let lid = (worker.lid)();
            let (engine, backend) = worker.parts();
            let result = engine.poll(backend, lid);
            worker.check_connection(&result);
            let outcome = match result {
                Ok(None) => Outcome::answer_none(),
                Ok(Some(end)) => {
                    tracing::info!("the trial timed out and was taken back");
                    let timed_out = worker.end_reverted(TrialOutcome::TimedOut);
                    if let TrialEnd::Reverted {
                        record_problem: Some(problem),
                        ..
                    } = end
                    {
                        tracing::warn!(%problem, "after taking back the trial");
                    }
                    Outcome::answer_none().with(timed_out)
                }
                Err(error) => {
                    tracing::error!(%error, "taking back the trial that timed out failed");
                    let mut outcome = failed(0, &error);
                    outcome.response = None;
                    // A lost connection leaves the revert pending: `trial_ended` comes
                    // once the trial is taken back.
                    let ended = worker.take_back_failed(&error, TrialOutcome::TimedOut);
                    with_ended(outcome, ended)
                }
            };
            ((), outcome)
        })
        .await;
    }

    /// Tries every [`REVERT_RETRY`] to reach the display while a revert is pending; the
    /// recovery that runs on connecting takes the trial back.
    async fn retry_revert(&self) {
        loop {
            tokio::time::sleep(REVERT_RETRY).await;
            let (done, _) = self
                .run(|worker| {
                    if !worker.revert_pending {
                        return (true, Outcome::answer_none());
                    }
                    match worker.ensure_backend() {
                        Ok(()) => (true, Outcome::answer_none()),
                        Err(error) => {
                            tracing::debug!(%error, "the trial's revert still waits");
                            (false, Outcome::answer_none())
                        }
                    }
                })
                .await;
            if done {
                return;
            }
        }
    }

    /// Runs a request in a task of its own, so it completes even when the client goes.
    async fn request(
        &self,
        id: u64,
        op: impl FnOnce(&mut Worker) -> Outcome + Send + 'static,
    ) -> Response {
        let this = self.clone();
        let task = tokio::spawn(async move { this.run(move |worker| ((), op(worker))).await });
        match task.await {
            Ok((_, Some(response))) => response,
            Ok((_, None)) | Err(_) => {
                tracing::error!("a request to apply failed unexpectedly");
                Response::error(
                    Some(id),
                    ErrorCode::Internal,
                    "the request failed unexpectedly; see the daemon's log",
                )
            }
        }
    }

    /// Runs `op` on the blocking pool with the engine, once the engine is free, then, still
    /// holding the engine, brings the trial's slot up to date and publishes the events.
    async fn run<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Worker) -> (T, Outcome) + Send + 'static,
    ) -> (T, Option<Response>) {
        let _queued = Queued::enter(&self.queued);
        let mut worker: OwnedMutexGuard<Worker> = self.worker.clone().lock_owned().await;
        if self.stopping.load(Ordering::SeqCst) {
            drop(worker);
            // The daemon is going down: this call is never made, and ends with the runtime.
            return std::future::pending().await;
        }
        worker.clock.stamp();
        let had_trial = worker.engine.trial_deadline().is_some();
        let was_pending = worker.revert_pending;
        let (mut worker, (value, outcome)) = tokio::task::spawn_blocking(move || {
            let touches = worker.link.touches();
            let result = op(&mut worker);
            worker.place_asked_apply();
            // The daemon touched the display: what is on screen now is its own doing.
            if worker.link.touches() != touches {
                worker.note_screen();
            }
            (worker, result)
        })
        .await
        .expect("the engine panicked");
        // A trial that ended with the connection lost was not taken back: its record waits.
        if had_trial && worker.engine.trial_deadline().is_none() && worker.backend.is_none() {
            worker.revert_pending = true;
        }
        let mut events = std::mem::take(&mut worker.events);
        events.extend(outcome.events);
        self.sync_trial(&worker, &mut events, !was_pending);
        for event in &events {
            self.events.publish(event);
        }
        drop(worker);
        (value, outcome.response)
    }

    /// Follows the engine's trial. When its deadline changed, the trial the slot followed
    /// is over: its timer goes. Every call that ends a trial sends its `trial_ended` (or
    /// leaves the revert pending); one that did not would get a `trial_ended` that claims
    /// nothing. A new trial arms its timer. A revert that became pending starts the
    /// retries, unless they run already (`!newly`).
    fn sync_trial(&self, worker: &Worker, events: &mut Vec<Event>, newly: bool) {
        let deadline = worker.engine.trial_deadline();
        let mut slot = self.trial.lock().unwrap();
        slot.revert_pending = worker.revert_pending;
        slot.revert_failed.clone_from(&worker.revert_failed);
        slot.asked_back = worker.asked_back;
        if worker.revert_pending && newly {
            let this = self.clone();
            tokio::spawn(async move { this.retry_revert().await });
        }
        if slot.deadline == deadline {
            return;
        }
        if slot.deadline.is_some() {
            if let Some(timer) = slot.timer.take() {
                timer.abort();
            }
            if !worker.revert_pending
                && !events
                    .iter()
                    .any(|event| matches!(event, Event::TrialEnded { .. }))
            {
                // Every engine call that ends a trial says how, so this is not reached. If
                // it were, nothing tells whether the layout before is back: say no more
                // than that, before the start of a trial that may follow in the same call.
                debug_assert!(false, "a trial ended and no call said how");
                tracing::error!("a trial ended and no call said how");
                events.insert(
                    0,
                    Event::TrialEnded {
                        outcome: TrialOutcome::RevertFailed,
                        message: Some(UNTRACKED_END.to_owned()),
                    },
                );
            }
        }
        slot.deadline = deadline;
        if let Some(deadline) = deadline {
            let this = self.clone();
            let deadline = tokio::time::Instant::from_std(deadline);
            let timer = tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                // A task of its own, so stopping the timer cannot cut the revert short.
                tokio::spawn(async move { this.expire().await });
            });
            slot.timer = Some(timer.abort_handle());
        }
    }
}

/// The error of a `revert` (or `confirm`) that comes after a trial ended without its
/// revert.
const REVERT_FAILED: &str = "the trial layout is still shown: it could not be taken back";

/// The answer to a `revert` or `confirm` after a trial ended without its revert (`why`).
fn revert_failed(id: u64, why: Option<&str>) -> Outcome {
    Outcome::answer(Response::error(
        Some(id),
        ErrorCode::Internal,
        format!("{REVERT_FAILED}: {}", why.unwrap_or_default()),
    ))
}

/// `outcome`, followed by the trial's `trial_ended` if it ended.
fn with_ended(outcome: Outcome, ended: Option<Event>) -> Outcome {
    match ended {
        Some(event) => outcome.with(event),
        None => outcome,
    }
}

/// The message of a `trial_ended` the daemon cannot say more about (not reached).
const UNTRACKED_END: &str = "the daemon cannot tell whether the trial was taken back";

/// The warning of a `revert` that comes after the trial was taken back at its deadline.
const LATE_REVERT: &str = "the trial was already taken back: its time was up";

/// The same, where an earlier `revert` asked in time and the recovery finished it.
const LATE_REVERT_ASKED: &str = "the trial was already taken back, as asked";

/// The profile a source names, for the `applied` event.
fn profile_of(source: &LayoutSource) -> Option<String> {
    match source {
        LayoutSource::Profile(name) => Some(name.clone()),
        _ => None,
    }
}

/// The engine's source for a target, or the answer refusing it.
fn layout_source(id: u64, target: Target) -> Result<LayoutSource, Response> {
    match target {
        Target::Profile { name } => Ok(LayoutSource::Profile(name)),
        Target::Layout { layout } => Ok(LayoutSource::Layout(layout)),
        Target::Preset { .. } => Err(Response::error(
            Some(id),
            ErrorCode::NotImplemented,
            "the daemon does not make presets by name yet; send the preset's layout",
        )),
    }
}

fn no_display(id: u64, error: String) -> Response {
    Response::error(Some(id), ErrorCode::Internal, error)
}

/// The result of an apply or a confirmed trial.
fn apply_result(
    saved: &SaveResult,
    fingerprint: String,
    problems: &[RecordProblem],
) -> ApplyResult {
    let (profile, save) = match saved {
        SaveResult::Off => (None, None),
        SaveResult::Unchanged(name) => (Some(name.clone()), Some(SaveKind::Unchanged)),
        SaveResult::Created(name) => (Some(name.clone()), Some(SaveKind::Created)),
        SaveResult::Replaced(name) => (Some(name.clone()), Some(SaveKind::Replaced)),
    };
    ApplyResult {
        saved: profile.is_some(),
        profile,
        save,
        fingerprint: Some(fingerprint),
        warnings: problems.iter().map(ToString::to_string).collect(),
    }
}

/// After an apply the user asked for: the profile of the setup kept for `status` may be
/// another one now, and the apply may change no output, so no look would follow.
fn follow_choice(kept: &Mutex<Option<SetupStatus>>, engine: &Engine, applied: &Fingerprint) {
    let applied_to = applied.to_string();
    if let Some(setup) = kept.lock().unwrap().as_mut()
        && setup.fingerprint == applied_to
    {
        setup.profile = engine.profile_for(applied);
    }
}

/// The answer to an engine error, and the `apply_failed` event when the answer is one. The
/// message is the one the in-process apply gives ([`error_message`]).
/// A setup the engine saw, as `status` and `setup_changed` tell it.
fn setup_status(setup: SeenSetup) -> SetupStatus {
    SetupStatus {
        fingerprint: setup.fingerprint.to_string(),
        profile: setup.profile,
        connectors: setup.connectors.iter().map(ToString::to_string).collect(),
    }
}

/// The `expect` of `trial_apply` as the engine takes it; a monitor or connector named
/// twice is refused, as no setup has that.
fn expected_setup(
    expect: Vec<ExpectedMonitor>,
) -> Result<BTreeMap<MonitorId, ConnectorName>, String> {
    let mut setup = BTreeMap::new();
    let mut connectors = BTreeSet::new();
    for ExpectedMonitor { monitor, connector } in expect {
        if !connectors.insert(connector.clone()) {
            return Err(format!("`expect` names connector {connector} twice"));
        }
        if setup.insert(monitor.clone(), connector).is_some() {
            return Err(format!("`expect` names monitor {monitor} twice"));
        }
    }
    Ok(setup)
}

fn failed(id: u64, error: &EngineError) -> Outcome {
    let failure = match error {
        EngineError::SetupChanged => {
            return Outcome::answer(Response::error(
                Some(id),
                ErrorCode::SetupChanged,
                error.to_string(),
            ));
        }
        EngineError::TrialInProgress | EngineError::NoTrial | EngineError::NotStarted => {
            return Outcome::answer(Response::error(
                Some(id),
                ErrorCode::InvalidState,
                error.to_string(),
            ));
        }
        EngineError::Journal(_) | EngineError::Save(_) | EngineError::RescueQuery { .. } => {
            return Outcome::answer(Response::error(
                Some(id),
                ErrorCode::Internal,
                error.to_string(),
            ));
        }
        EngineError::Source(_)
        | EngineError::Query(_)
        | EngineError::Setup(_)
        | EngineError::Resolve(_) => ApplyFailure::REFUSED,
        EngineError::Apply { error, .. } => ApplyFailure::from(error),
    };
    let message = error_message(error);
    tracing::warn!(%message, ?failure, "an apply failed");
    Outcome::answer(Response::error_with(
        Some(id),
        ErrorCode::ApplyFailed,
        message.clone(),
        &failure,
    ))
    .with(Event::ApplyFailed { message, failure })
}

#[cfg(test)]
mod tests;
