//! Window manager integration (SPEC §4.4): while a profile is active the daemon keeps a
//! snapshot of the workspaces and windows, and after a layout or setup change it puts them
//! back.
//!
//! What may be recorded and when a restore is due is decided by the
//! [`SnapshotTracker`](crabrandr_core::wm::snapshot::SnapshotTracker); this module feeds it
//! and carries out what it says, in one task, so only one restore ever runs.
//!
//! # The active profile
//!
//! The profile that matches the setup on screen. There is none while the display cannot be
//! reached, while a trial runs or its revert is pending (the trial's layout is not yet the
//! user's choice), or when no profile matches.
//!
//! When the profile restored last is gone, as after a delete or a rename, and the setup is
//! the same, nothing is moved (R-GUI-4), also not after the window manager is restarted or
//! reconnected. The profile that takes its place is recorded at once if it has no snapshot
//! or the same one, as after a rename. Otherwise its snapshot is left alone and nothing is
//! recorded until the display changes or a layout is applied, which restores it, or the
//! user chooses or saves that profile: then its snapshot is set aside and what is on screen
//! is recorded. A daemon that already holds recording and may move no windows, as a
//! paused one, takes that up once it may.
//!
//! # What it hears
//!
//! - The window manager's events, over its subscription.
//! - That the display changes, through the [`WmLink`](super::link::WmLink): every apply
//!   suspends the tracker before it touches the display, and the match-and-apply loop
//!   suspends it for every change the display reports. A restore waits until the display
//!   was quiet for the debounce time.
//! - The daemon's own events, such as `trial_ended`.
//!
//! Before anything read from the window manager is used, a
//! [barrier](WmIntegration::barrier) makes sure that every event it sent before the read has
//! reached the tracker. A restore is carried out one command at a time and stops as soon as
//! the tracker is suspended anew, so it does not go on moving things during an apply.
//!
//! # Paused
//!
//! A paused daemon moves no windows (R-DMN-5): a restore that is due then, or that stems
//! from a change seen during the pause, is not run, and the tracker stays suspended, so
//! the snapshot is kept. So does a restore the pause cut off. A later apply, or a change
//! seen while active, is restored again. While nothing suspends the tracker it goes on
//! recording, paused or not. The restore of an apply the user asked for runs all the same.
//!
//! # A window manager restart
//!
//! An in-place restart keeps windows and workspaces where they are and gives every
//! container a new id. The restart alone moves nothing: when the window manager announces
//! it while the tracker is recording, and nothing else suspends the tracker since, the due
//! restore is empty and recording goes on, paused or not. That takes the process that was
//! restored or recorded last: another one, started anew after a failed restart, gets an
//! ordinary restore. A restore that was already due is planned from what the restarted
//! window manager shows, matching windows by X11 window id (R-WM-4).
//!
//! # Without a window manager
//!
//! It is connected to only while a profile is active. When it cannot be reached that is
//! logged once, and the connection is tried again with the same waits as the display's
//! (R-WM-6). Every call to it runs on the blocking pool, so a slow one holds nothing else.

use std::{path::PathBuf, sync::Arc, thread, time::Duration};

use crabrandr_core::{
    config::RestoreConfig,
    model::Fingerprint,
    wm::{
        CommandOutcome, WmCommand, WmError, WmEvent, WmIntegration, WmOutput, WmSnapshot, WmState,
        WmSubscription,
        persist::{SnapshotStore, StoredSnapshot},
        restore::plan_restore,
        snapshot::{ReadTicket, SnapshotUpdate},
    },
};
use tokio::{
    sync::{Notify, mpsc},
    time::Instant,
};

use super::{
    Applies, Events,
    link::WmLink,
    matching::{Backoff, Intake},
};
use crate::engine::ActiveProfile;

/// The task's name on the event hub.
const LISTENER: &str = "window-manager";

/// How long the window manager may take to announce a barrier before events count as
/// missed.
const BARRIER_TIMEOUT: Duration = Duration::from_secs(5);

/// What to say when the barrier fails: an older i3 does not know `SEND_TICK`.
const NEEDS_TICK: &str = "crabrandr needs i3 4.15 or later";

/// How long after a failed call the events already on their way are waited for: the
/// announcement of a restart can arrive after the call that the restart broke.
const LAST_EVENTS: Duration = Duration::from_millis(500);

/// How long after its announcement a restart explains missed events. A window manager that
/// comes back later is not the one that restarted in place.
const RESTART_TIME: Duration = Duration::from_secs(30);

/// How often the forwarding thread checks that the task still listens.
const FORWARD_CHECK: Duration = Duration::from_millis(250);

/// A window manager connection the daemon can move to the blocking pool.
pub type Wm = Box<dyn WmIntegration + Send>;

/// Opens a connection to the window manager.
pub type ConnectWm = Box<dyn FnMut() -> Result<Wm, WmError> + Send>;

/// What the daemon needs to track and restore.
pub struct WmConfig {
    pub connect: ConnectWm,
    /// The snapshots are kept in here.
    pub state_dir: PathBuf,
    /// The `[restore]` table (R-WM-5).
    pub restore: RestoreConfig,
    /// How long the display must be quiet before a restore (`debounce_ms`).
    pub settle: Duration,
}

/// The profile and setup a restore was for, and what tells a later change apart.
struct Restored {
    name: String,
    setup: Fingerprint,
    /// How often the user had chosen a profile for the setup, as last seen; `None` if
    /// that was never readable.
    times_chosen: Option<i64>,
    /// The time of the last display change or apply before the restore.
    at: Option<Instant>,
}

impl Restored {
    /// Of `profile`, keeping the count `before` had for its setup when it cannot be read.
    fn of(profile: &ActiveProfile, at: Option<Instant>, before: Option<&Self>) -> Self {
        let known = before
            .filter(|before| before.setup == profile.fingerprint)
            .and_then(|before| before.times_chosen);
        Self {
            name: profile.name.clone(),
            setup: profile.fingerprint.clone(),
            times_chosen: profile.times_chosen.or(known),
            at,
        }
    }

    /// Whether the user has since chosen `profile`. What a rename or duplicate records is
    /// not counted, also after a choice of another profile that was never seen.
    fn chosen_since(&self, profile: &ActiveProfile) -> bool {
        profile.chosen.as_ref() == Some(&profile.name)
            && self.times_chosen.is_some_and(|seen| {
                profile
                    .times_chosen
                    .is_some_and(|now| now > seen.max(profile.kept_at))
            })
    }
}

type Item = Result<WmEvent, WmError>;

/// The events of one subscription.
enum Stream {
    Forwarded(mpsc::UnboundedReceiver<Item>),
    #[cfg(test)]
    Polled(WmSubscription, Duration),
}

impl Stream {
    fn new(subscription: WmSubscription, intake: Intake) -> Self {
        match intake {
            Intake::Thread => Self::Forwarded(forward(subscription)),
            #[cfg(test)]
            Intake::Poll(every) => Self::Polled(subscription, every),
        }
    }

    /// The next item; `None` when delivery ended.
    async fn next(&mut self) -> Option<Item> {
        match self {
            Self::Forwarded(receiver) => receiver.recv().await,
            #[cfg(test)]
            Self::Polled(subscription, every) => loop {
                match subscription.try_recv() {
                    Ok(item) => return Some(item),
                    Err(std::sync::mpsc::TryRecvError::Empty) => tokio::time::sleep(*every).await,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return None,
                }
            },
        }
    }
}

/// Hands the events of `subscription` to the runtime from a thread of its own, which ends,
/// dropping the subscription, once delivery ends or nobody listens.
fn forward(subscription: WmSubscription) -> mpsc::UnboundedReceiver<Item> {
    let (sender, items) = mpsc::unbounded_channel();
    let spawned = thread::Builder::new()
        .name("crabrandr-wm-events".to_owned())
        .spawn(move || {
            loop {
                match subscription.recv_timeout(FORWARD_CHECK) {
                    Ok(item) => {
                        if sender.send(item).is_err() {
                            return;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if sender.is_closed() {
                            return;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });
    if let Err(error) = spawned {
        // The sender went with the closure: the task sees delivery end and tries again.
        tracing::error!(%error, "cannot start the thread that watches the window manager");
    }
    items
}

struct Session {
    /// `None` only while a call runs.
    wm: Option<Wm>,
    events: Stream,
}

/// When the task should look again without being woken.
type Next = Option<Instant>;

/// The window manager task. See the [module docs](self).
pub struct WmLoop {
    applies: Applies,
    events: Events,
    link: WmLink,
    connect: Option<ConnectWm>,
    store: SnapshotStore,
    restore: RestoreConfig,
    settle: Duration,
    intake: Intake,
    session: Option<Session>,
    backoff: Backoff,
    retry_at: Next,
    /// That the window manager cannot be reached has been logged.
    reported: bool,
    /// A snapshot that cannot be read or written has been logged.
    reported_store: bool,
    /// What the last restore was for.
    restored: Option<Restored>,
    /// The snapshot of that profile as last read or recorded.
    last: Option<WmSnapshot>,
    /// The setup, and the time of the last display change, for which nothing is restored or
    /// recorded as the profile restored last is gone.
    held: Option<(Fingerprint, Option<Instant>)>,
    /// The window manager process last restored or recorded.
    process: Option<u32>,
    /// When the window manager last announced a restart.
    restarting: Option<Instant>,
    /// Something happened since the last snapshot update.
    dirty: bool,
    /// That a restore the pause refused is held back has been logged, until a restore ends it.
    hold_logged: bool,
}

impl WmLoop {
    pub fn new(applies: Applies, events: Events, config: WmConfig) -> Self {
        let link = applies.wm().clone();
        Self {
            applies,
            events,
            link,
            connect: Some(config.connect),
            store: SnapshotStore::new(config.state_dir),
            restore: config.restore,
            settle: config.settle,
            intake: Intake::Thread,
            session: None,
            backoff: Backoff::default(),
            retry_at: None,
            reported: false,
            reported_store: false,
            restored: None,
            last: None,
            held: None,
            process: None,
            restarting: None,
            dirty: false,
            hold_logged: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn polling(mut self, every: Duration) -> Self {
        self.intake = Intake::Poll(every);
        self
    }

    /// Runs until the runtime stops.
    pub async fn run(mut self) {
        let (queue, mut heard) = mpsc::channel(super::OUTBOUND_QUEUE);
        let kick = Arc::new(Notify::new());
        self.events
            .subscribe_internal(LISTENER, queue.clone(), kick.clone());
        let link = self.link.clone();
        loop {
            let next = self.step().await;
            tokio::select! {
                item = next_item(&mut self.session) => self.heard(item),
                () = link.poked() => {}
                _ = heard.recv() => {}
                () = kick.notified() => {
                    while heard.try_recv().is_ok() {}
                    self.events
                        .subscribe_internal(LISTENER, queue.clone(), kick.clone());
                }
                () = sleep_until(next), if next.is_some() => {}
            }
        }
    }

    /// Does what is due now: connects, restores or records.
    async fn step(&mut self) -> Next {
        if self.link.tracker().is_tracking() && !self.dirty {
            return None;
        }
        let profile = self.applies.active_profile().await?;
        if self.session.is_none() {
            if let Some(at) = self.retry_at.filter(|at| *at > Instant::now()) {
                return Some(at);
            }
            if !self.open().await {
                return self.retry_at;
            }
        }
        let shown = (
            profile.fingerprint.clone(),
            self.link.settled_at(Duration::ZERO),
        );
        let tracking = self.link.tracker().is_tracking();
        let held = !tracking && self.held.as_ref() == Some(&shown);
        // Gone with no display change or apply since its restore.
        let gone = self.restored.as_ref().is_some_and(|last| {
            last.setup == profile.fingerprint
                && last.name != profile.name
                && !profile.saved.contains(&last.name)
                && last.at == shown.1
        });
        if held || gone {
            if !self.may_take_over(&profile, held) {
                if tracking {
                    self.link.tracker().on_setup_change();
                }
                if !held {
                    tracing::info!(
                        profile = %profile.name,
                        "the profile on screen is gone; not recording the workspaces until \
                         the display changes, a layout is applied or a profile is saved"
                    );
                    self.held = Some(shown);
                }
                return None;
            }
            if tracking {
                self.restored = Some(Restored::of(&profile, shown.1, self.restored.as_ref()));
            }
        }
        if tracking {
            // A change the display has not reported, such as a lid that closed, or another
            // profile preferred for this setup.
            if !self
                .restored
                .as_ref()
                .is_some_and(|last| last.name == profile.name && last.setup == profile.fingerprint)
            {
                self.link.setup_changed();
            } else {
                self.restored = Some(Restored::of(&profile, shown.1, self.restored.as_ref()));
                self.dirty = false;
                return self.record(&profile).await;
            }
        }
        self.held = None;
        // The match-and-apply loop may be about to apply; it wakes this task after.
        if !self.link.has_looked() || self.link.restore_held() {
            return None;
        }
        if let Some(at) = self
            .link
            .settled_at(self.settle)
            .filter(|at| *at > Instant::now())
        {
            return Some(at);
        }
        self.restore(&profile).await
    }

    /// Whether `profile` may be recorded in place of one that is gone, without moving
    /// anything: its snapshot holds nothing; or, before recording is `held`, what the other
    /// one's held; or the user has chosen it since, and its snapshot could be set aside.
    /// While recording is suspended that takes a restore, so it waits until windows may be
    /// moved: a snapshot set aside before would leave the profile with none.
    fn may_take_over(&mut self, profile: &ActiveProfile, held: bool) -> bool {
        match self.store.load(&profile.name) {
            Ok(None) => true,
            Ok(Some(stored)) if !held && self.last.as_ref() == Some(&stored.snapshot) => true,
            Ok(Some(_)) => {
                let chosen = self.restored.as_mut().is_some_and(|last| {
                    let chosen = last.chosen_since(profile);
                    // Never readable so far: the first count seen is where it starts from.
                    last.times_chosen = last.times_chosen.or(profile.times_chosen);
                    chosen
                });
                chosen
                    && (self.link.tracker().is_tracking()
                        || self.link.may_move(&profile.fingerprint))
                    && self.set_aside(&profile.name)
            }
            Err(error) => {
                self.report_store(&error);
                false
            }
        }
    }

    /// Keeps the snapshot of `profile` under another name; whether that worked.
    fn set_aside(&mut self, profile: &str) -> bool {
        match self.store.set_aside(profile) {
            Ok(aside) => {
                if let Some(aside) = aside {
                    tracing::info!(
                        profile,
                        kept = %aside.display(),
                        "recording what is on screen; its earlier workspace snapshot is kept, \
                         rename it back to restore it"
                    );
                }
                true
            }
            Err(error) => {
                self.report_store(&error);
                false
            }
        }
    }

    /// Takes in one item of the window manager's subscription.
    fn heard(&mut self, item: Option<Item>) {
        match item {
            Some(Ok(event)) => {
                self.take_in(event);
                match event {
                    WmEvent::WorkspacesChanged | WmEvent::WindowsChanged => self.dirty = true,
                    WmEvent::Exiting => self.lose("it is exiting"),
                    _ => {}
                }
            }
            Some(Err(error)) => self.lose(&error.to_string()),
            None => self.lose("its events ended"),
        }
    }

    fn take_in(&mut self, event: WmEvent) {
        if event == WmEvent::Restarting {
            self.restarting = Some(Instant::now());
        }
        self.link.wm_event(event);
    }

    /// [`lose`](Self::lose) after a failed call: what the window manager had already sent
    /// is taken in first, up to an announced restart.
    async fn lose_after_events(&mut self, why: &str) {
        let deadline = Instant::now() + LAST_EVENTS;
        while let Some(session) = self.session.as_mut() {
            match tokio::time::timeout_at(deadline, session.events.next()).await {
                Ok(Some(Ok(event))) => {
                    self.take_in(event);
                    if event == WmEvent::Restarting {
                        break;
                    }
                }
                _ => break,
            }
        }
        self.lose(why);
    }

    /// Connects and subscribes.
    async fn open(&mut self) -> bool {
        let Some(mut connect) = self.connect.take() else {
            return false;
        };
        let opened = tokio::task::spawn_blocking(move || {
            let opened = connect().and_then(|wm| {
                let subscription = wm.subscribe()?;
                Ok((wm, subscription))
            });
            (connect, opened)
        })
        .await;
        let Ok((connect, opened)) = opened else {
            tracing::error!("connecting to the window manager panicked; giving up on it");
            self.retry_at = None;
            return false;
        };
        self.connect = Some(connect);
        match opened {
            Ok((wm, subscription)) => {
                tracing::info!("connected to the window manager");
                self.session = Some(Session {
                    wm: Some(wm),
                    events: Stream::new(subscription, self.intake),
                });
                self.reported = false;
                // No resync is needed here: the tracker starts suspended and is suspended
                // again by `lose`, and it resumes only after a restore, which needs a
                // connection.
                true
            }
            Err(error) => {
                if self.reported {
                    tracing::debug!(%error, "the window manager still cannot be reached");
                } else {
                    tracing::info!(
                        %error,
                        "cannot reach the window manager; workspaces and windows are not \
                         tracked or restored until it can be"
                    );
                    self.reported = true;
                }
                self.retry_at = Some(Instant::now() + self.backoff.next());
                false
            }
        }
    }

    /// Drops the connection; it is opened again later.
    fn lose(&mut self, why: &str) {
        if self.session.take().is_none() {
            return;
        }
        tracing::warn!(why, "lost the window manager");
        self.reported = true;
        self.link.wm_event(WmEvent::Resync);
        self.retry_at = Some(Instant::now() + self.backoff.next());
    }

    /// Runs `call` with the window manager on the blocking pool, then a barrier, and takes
    /// in every event up to it. `None` when the connection was lost on the way.
    async fn ask<T: Send + 'static>(
        &mut self,
        call: impl FnOnce(&mut dyn WmIntegration) -> Result<T, WmError> + Send + 'static,
    ) -> Option<T> {
        let mut wm = self.session.as_mut()?.wm.take()?;
        let asked = tokio::task::spawn_blocking(move || {
            let answer = call(&mut *wm).map(|answer| (answer, wm.barrier()));
            (wm, answer)
        })
        .await;
        let Ok((wm, answer)) = asked else {
            self.lose("a call to it panicked");
            return None;
        };
        self.session.as_mut()?.wm = Some(wm);
        let (answer, token) = match answer {
            Ok((answer, Ok(token))) => (answer, token),
            Ok((_, Err(error))) => {
                self.lose_after_events(&format!("{error}; {NEEDS_TICK}"))
                    .await;
                return None;
            }
            Err(error) => {
                self.lose_after_events(&error.to_string()).await;
                return None;
            }
        };
        let deadline = Instant::now() + BARRIER_TIMEOUT;
        loop {
            let events = &mut self.session.as_mut()?.events;
            match tokio::time::timeout_at(deadline, events.next()).await {
                Ok(Some(Ok(WmEvent::Barrier(seen)))) if seen == token => return Some(answer),
                Ok(item) => self.heard(item),
                Err(_) => {
                    self.lose(&format!("it did not answer the barrier; {NEEDS_TICK}"));
                    return None;
                }
            }
        }
    }

    /// Restores the active profile's snapshot if the tracker says a restore is due
    /// (R-WM-3).
    async fn restore(&mut self, profile: &ActiveProfile) -> Next {
        // Taken before anything is read: a later suspension outdates all of it.
        let read = self.link.tracker().begin_read();
        let Some((outputs, process)) = self.ask(|wm| Ok((wm.outputs()?, wm.process()?))).await
        else {
            return self.retry_at;
        };
        if self.overtaken(read) {
            return Some(Instant::now());
        }
        // Not due while the window manager's outputs are not the profile's: its next event
        // brings us back here.
        let ticket = self.link.tracker().restore_due(
            true,
            &profile.setup,
            Some(&profile.layout),
            Some(&outputs),
        )?;
        let at = self.link.settled_at(Duration::ZERO);
        // Nothing to put back: the restarted window manager kept the arrangement, and what
        // it shows may hold changes made just before the restart.
        let restarted = self.link.tracker().only_restarted()
            && process.is_some()
            && process == self.process
            && self
                .restarting
                .is_some_and(|since| since.elapsed() < RESTART_TIME)
            && self
                .restored
                .as_ref()
                .is_some_and(|last| last.name == profile.name && last.setup == profile.fingerprint);
        self.restored = Some(Restored::of(profile, at, self.restored.as_ref()));
        let executed = if restarted {
            tracing::debug!(profile = %profile.name, "the window manager restarted");
            Ok(Vec::new())
        } else if self.link.claim_move(&profile.fingerprint) {
            self.carry_out(profile, outputs, read).await
        } else {
            // Hands off. What is on screen may be what the window manager made of the
            // change, not what the user arranged: it is not recorded either.
            if !std::mem::replace(&mut self.hold_logged, true) {
                tracing::info!(
                    profile = %profile.name,
                    "paused: not moving or recording workspaces and windows for a change seen \
                     while paused; `resume` alone does not restart it, a later apply or a change \
                     seen while not paused does"
                );
            }
            return None;
        };
        let resumed = self.link.tracker().finish_restore(ticket, &executed);
        if resumed {
            self.hold_logged = false;
            self.process = process;
            self.link.restored();
            tracing::debug!(profile = %profile.name, "restore done; recording again");
            self.backoff.reset();
            self.dirty = true;
        }
        // Suspended anew: the next step waits for the display to settle.
        Some(Instant::now())
    }

    /// Whether the tracker was suspended, or a restore finished, since `read` was taken.
    fn overtaken(&self, read: ReadTicket) -> bool {
        self.link.tracker().begin_read() != read
    }

    /// Plans the restore and executes it. `Err` when it did not run to the end.
    async fn carry_out(
        &mut self,
        profile: &ActiveProfile,
        outputs: Vec<WmOutput>,
        read: ReadTicket,
    ) -> Result<Vec<CommandOutcome>, WmError> {
        let cut_off = || WmError::Connection("the restore was cut off".to_owned());
        let Some(stored) = self.load(&profile.name) else {
            return Ok(Vec::new());
        };
        self.last = Some(stored.snapshot.clone());
        let state: WmState = self.ask(|wm| wm.state()).await.ok_or_else(cut_off)?;
        let commands: Vec<WmCommand> = plan_restore(
            &stored.snapshot,
            &outputs,
            &state,
            &profile.setup,
            &profile.layout,
            &self.restore,
        )
        .commands;
        if !commands.is_empty() {
            tracing::info!(
                profile = %profile.name,
                commands = commands.len(),
                "restoring workspaces and windows"
            );
        }
        let mut outcomes = Vec::with_capacity(commands.len());
        for command in commands {
            if self.overtaken(read) || !self.link.may_move(&profile.fingerprint) {
                return Err(cut_off());
            }
            let executed = self
                .ask(move |wm| wm.execute(std::slice::from_ref(&command)))
                .await
                .ok_or_else(cut_off)?;
            for outcome in &executed {
                if let CommandOutcome::Failed { reason } = outcome {
                    tracing::debug!(%reason, "a restore command failed");
                }
            }
            outcomes.extend(executed);
        }
        Ok(outcomes)
    }

    /// The snapshot of `profile`, empty if it has none; `None` if its file cannot be used.
    fn load(&mut self, profile: &str) -> Option<StoredSnapshot> {
        match self.store.load(profile) {
            Ok(stored) => Some(stored.unwrap_or_else(|| StoredSnapshot::new(Default::default()))),
            Err(error) => {
                self.report_store(&error);
                None
            }
        }
    }

    fn report_store(&mut self, error: &dyn std::fmt::Display) {
        if !self.reported_store {
            tracing::warn!(%error, "cannot use a workspace snapshot");
            self.reported_store = true;
        }
    }

    /// Records what the window manager shows, if the tracker lets it (R-WM-1, R-WM-2).
    async fn record(&mut self, profile: &ActiveProfile) -> Next {
        let ticket = self.link.tracker().begin_read();
        let Some((outputs, state, process)) = self
            .ask(|wm| Ok((wm.outputs()?, wm.state()?, wm.process()?)))
            .await
        else {
            return self.retry_at;
        };
        let mut stored = self.load(&profile.name)?;
        let update = self.link.tracker().update(
            ticket,
            &stored.snapshot,
            &outputs,
            &state,
            &profile.setup,
            &profile.layout,
        );
        match update {
            SnapshotUpdate::Updated(snapshot) => {
                self.process = process;
                stored.snapshot = snapshot;
                if let Err(error) = self.store.save(&profile.name, &mut stored) {
                    self.report_store(&error);
                }
            }
            SnapshotUpdate::Unchanged => self.process = process,
            SnapshotUpdate::Ignored(reason) => {
                tracing::debug!(?reason, "not recording the workspaces");
            }
        }
        self.last = Some(stored.snapshot);
        // Suspended by what the barrier brought in: go on to the restore. Changed by it:
        // what was read may be old, so read again.
        (self.dirty || !self.link.tracker().is_tracking()).then(Instant::now)
    }
}

async fn next_item(session: &mut Option<Session>) -> Option<Item> {
    match session {
        Some(session) => session.events.next().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
