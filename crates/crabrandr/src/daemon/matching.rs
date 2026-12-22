//! The match-and-apply loop (R-DMN-1, R-DMN-2, R-DMN-3, R-DMN-5): the daemon applies the
//! profile of the setup on screen, at start and whenever the setup changes.
//!
//! The loop subscribes to the display's changes, then looks at the setup at once: a change
//! before the subscription is in what it sees, one after is reported. Change events are
//! debounced ([`Debouncer`], `debounce_ms`, R-X11-4), so a dock that reports its outputs one
//! by one leads to one look, after the last of them. Every look and every apply goes through
//! [`Applies::apply_automatic`] with [`Automatic::Matching`]: one at a time with every other
//! apply, behind the pause permit, and nothing at all when the profile's layout is already
//! on screen (R-DMN-3).
//!
//! # When it looks
//!
//! A lid change ([`watch_lid`](super::watch_lid)) is debounced with the display's changes.
//!
//! - At start, and after every new subscription (a lost connection was restored): whatever
//!   the setup is, its profile is applied unless shown.
//! - After a settled burst that holds a monitor plugged in or out: likewise, as the monitor
//!   may be back on another connector, or off.
//! - After a settled burst of other changes (a mode, a position, an EDID): only when the
//!   setup's fingerprint differs from the one it last saw. A changed layout on the same
//!   setup is not a setup change; the daemon's own applies cause such changes, and so does
//!   `xrandr` run by hand.
//!
//! # A layout made outside the daemon
//!
//! After a settled burst in which no monitor came or went, before the look, the loop asks
//! whether the layout on screen is one the daemon did not make (SPEC §7 case 10,
//! [`Applies::external_candidate`]). If it is, and no change is reported for another
//! `debounce_ms` (at least [`STAY_MIN`]), the loop has it saved as the setup's profile
//! ([`Applies::save_external`], with `auto_save`, R-PROF-7). A change reported in between
//! drops it; the burst that change starts is checked on its own. A burst with an event seen
//! while paused is never saved (R-DMN-5). While a trial runs or its revert is pending the
//! check waits, like a look.
//!
//! The fingerprint it last saw is kept whatever the look led to: applied, already shown,
//! paused, no profile, or a failed apply. So the events a failed apply and its rollback
//! cause do not lead to another look; the next setup change does. When the `pre_apply`
//! hooks changed the setup, the fingerprint kept is the one before the hooks, so the next
//! settled burst looks again even when the change was reported only as a changed output
//! (a monitor swapped on the same connector).
//!
//! # An apply that failed is tried again
//!
//! A dock may not be ready yet when its monitors are first seen, and the driver then fails a
//! configure of a layout it can show. After such a failure
//! ([retryable](crabrandr_core::backend::ApplyError::is_retryable), the layout before
//! restored) the loop tries again after each of [`RETRY_WAITS`]; the backend takes its gentler
//! route within every try. It all counts as one apply: the `pre_apply` hooks ran before the
//! first try, workspaces are restored after the last ([`WmLink`](super::link::WmLink) holds
//! that back), and only when the last try failed is the failure told (`apply_failed`, the
//! notification) and the chooser opened.
//!
//! No other try is made once a client asked for an apply or a trial, the daemon was paused,
//! the setup changed, or the layout on screen is not the one the failed try left. The first
//! two leave the setup without its layout, unless the client gave it one, so the failure is
//! told then, and the chooser waits for the pause or trial as always. A changed setup gets a
//! look of its own, and a layout made by hand is the user's answer. A look that is due goes
//! first, and a burst of changes settles before the next try; the changes the failed try
//! reported itself lead to a look that finds the setup unchanged, which stops nothing.
//!
//! A monitor may go and come back, as a failed try itself may make it do. Such a dock must not
//! keep the loop trying without anybody hearing of it:
//!
//! - Within one burst, the look finds the same setup and applies nothing. The next try comes
//!   when it is due, on the screen as the look found it.
//! - When it stays away longer, the setup without it gets a look of its own, which ends the
//!   tries. Their number is kept for [`COUNT_KEPT`]: the look at the setup that is back is an
//!   apply with its own hooks, but counts as the next of the four tries. A layout for that
//!   setup, or a failure that is told, ends the count.
//!
//! After the last try has failed, a monitor that comes back starts a new apply, like any other
//! look.
//!
//! # A dark screen
//!
//! After every look that did not find or put the wanted layout on screen, one output is
//! switched on if none is lit (SPEC §7 case 7), paused or not. After a look at a setup with
//! the fingerprint of the one before, however the look came about, only if none is enabled
//! at all.
//!
//! After a look at a setup that differs from the one before, which did not find or put the
//! wanted layout on screen, an output still enabled though disconnected (the monitor of a
//! dock that X11 keeps on its CRTC after an undock) is switched off (SPEC §7 case 12):
//! otherwise the window manager keeps its workspaces where nobody sees them. While paused
//! that is held back: `resume` makes it if the setup is still on screen, the screen did not
//! change meanwhile (what the user did while paused wins), or the look `resume` owes
//! makes it.
//!
//! # Trials, pause and an unknown setup
//!
//! While a trial runs or its revert is pending no look is made: a change that settles then
//! stays due, and the loop looks once the trial has ended (it hears `trial_ended`). A trial
//! that starts between the check and the apply makes the engine refuse; the change stays
//! due the same way.
//!
//! While paused the loop still looks, so `status` and `setup_changed` follow the setup, but
//! runs no `pre_apply` hook and applies nothing (R-DMN-5): the engine checks the pause
//! before the hooks, and the permit taken right before the apply stops one that a pause
//! during the hooks would let through. A look the pause refused is not lost: on `resume`
//! the loop looks once more, `debounce_ms` later. What the user settled on while paused
//! wins, though: an apply the user asked for (`apply`, a confirmed trial), or a later look
//! that found the layout to apply shown or nothing to apply, forgets the refused look, and
//! so does a refused look at a setup the user keeps. A later setup change is owed again.
//! The pause state ([`PauseState`](super::PauseState)) keeps this, also in its file, so a
//! daemon restarted while paused owes its first look only when the setup differs. A change
//! not yet settled at `resume` that ends on a setup the user keeps leads to no apply. If
//! nothing is owed, resuming applies nothing.
//!
//! With `on_unknown_setup = "chooser"` the loop opens the chooser instead: see the `chooser`
//! submodule.
//!
//! A setup no profile matches gets the preset of `on_unknown_setup = "preset:<name>"`,
//! through the same checks as a profile, and nothing otherwise (R-DMN-2); no preset while a
//! profile file cannot be read. So does a setup whose profile asks for a mode that is not
//! offered, after `apply_failed` (SPEC §7 case 5). The preset is not
//! saved, so the setup stays unknown; what keeps it from being applied over and over is
//! what holds for a profile: nothing while the setup is unchanged or the layout is shown.
//!
//! The loop hears the daemon's events (`trial_ended`, `resumed`) through the event hub.
//! When it falls behind there and is dropped, it subscribes again and looks once, as a
//! setup change may have waited for an event it missed.
//!
//! # The connection
//!
//! When the display cannot be reached, at start or later, or the subscription ends, the
//! loop keeps running and tries again: at once after a subscription that ran for a while,
//! then after [`RETRY_FIRST`], doubling up to [`RETRY_MAX`]. A subscription that lasts
//! [`RETRY_MAX`] starts the waits from the beginning again.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    thread,
    time::Duration,
};

use crabrandr_core::{
    backend::{BackendError, BackendEvent, EventReceiver},
    debounce::Debouncer,
    model::Fingerprint,
};
use tokio::{
    sync::{Notify, mpsc},
    time::Instant,
};

use super::{
    Again, Applies, AutoApplied, AutoApplyError, Automatic, Events, LidChanges,
    applies::{External, Screen},
    lid,
};
use crate::{
    chooser::OpenChooser,
    engine::{EngineError, Matched, NoLayout},
};

mod chooser;
use chooser::Offer;

/// The loop's name on the event hub.
const LISTENER: &str = "match-and-apply";

/// The first wait before connecting again.
pub const RETRY_FIRST: Duration = Duration::from_secs(1);
/// The longest wait before connecting again.
pub const RETRY_MAX: Duration = Duration::from_secs(30);

/// The least time a layout made outside the daemon must stay on screen before it is
/// saved, whatever `debounce_ms`: with a debounce of 0 every step of an `xrandr` run would
/// otherwise be saved.
pub(crate) const STAY_MIN: Duration = Duration::from_millis(100);

/// The waits before another try of an apply that the display could not carry out (R-DMN-1),
/// each from the end of the try before. A dock usually is ready within a second or two; the
/// last wait covers one that trains its links anew. Together they stay short enough that the
/// chooser still comes while the user waits for a picture.
pub const RETRY_WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(8),
];

/// How long the number of failed tries of a setup is kept once another setup took its place
/// (R-DMN-1). A dock that trains its links anew is back well within it; a monitor plugged in
/// later is a new apply.
pub(super) const COUNT_KEPT: Duration = Duration::from_secs(60);

/// How often the thread that forwards the display's changes checks that the loop still
/// listens, when no change comes.
const FORWARD_CHECK: Duration = Duration::from_millis(250);

/// The loop's settings.
#[derive(Debug, Clone)]
pub struct MatchConfig {
    /// The quiet period that ends a burst of changes (`debounce_ms`).
    pub debounce: Duration,
    /// The lid's changes ([`watch_lid`](super::watch_lid)); `None` when it is not watched.
    pub lid: Option<LidChanges>,
    /// What opens the chooser; `None` when nothing can.
    pub chooser: Option<Arc<dyn OpenChooser>>,
}

/// One item of the display's changes: an event, or the error that ends them.
type Change = Result<BackendEvent, BackendError>;

/// What a look found: what [`Applies::apply_automatic`] answered. Reported to tests.
pub(crate) type Look = Result<Matched, AutoApplyError>;

/// The waits between tries to connect: [`RETRY_FIRST`], doubled up to [`RETRY_MAX`].
#[derive(Debug, Clone, Default)]
pub(super) struct Backoff {
    next: Option<Duration>,
}

impl Backoff {
    pub(super) fn next(&mut self) -> Duration {
        let wait = self.next.unwrap_or(RETRY_FIRST);
        self.next = Some((wait * 2).min(RETRY_MAX));
        wait
    }

    pub(super) fn reset(&mut self) {
        self.next = None;
    }
}

/// How the display's changes reach the loop.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Intake {
    /// A thread waits for them and hands them over: no polling.
    Thread,
    /// Polled every so often, so a test in virtual time sees a change the fake display
    /// reported before the next tick, never after.
    #[cfg(test)]
    Poll(Duration),
}

/// The changes of one subscription.
enum Changes {
    Forwarded(mpsc::UnboundedReceiver<Change>),
    #[cfg(test)]
    Polled(EventReceiver, Duration),
}

impl Changes {
    fn new(receiver: EventReceiver, intake: Intake) -> Self {
        match intake {
            Intake::Thread => Self::Forwarded(forward(receiver)),
            #[cfg(test)]
            Intake::Poll(every) => Self::Polled(receiver, every),
        }
    }

    /// The next change; `None` when delivery ended without saying why.
    async fn next(&mut self) -> Option<Change> {
        match self {
            Self::Forwarded(receiver) => receiver.recv().await,
            #[cfg(test)]
            Self::Polled(receiver, every) => loop {
                match receiver.try_recv() {
                    Ok(change) => return Some(change),
                    Err(std::sync::mpsc::TryRecvError::Empty) => tokio::time::sleep(*every).await,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return None,
                }
            },
        }
    }
}

/// Hands the changes of `receiver` to the runtime from a thread of its own. The thread
/// ends, dropping the subscription, after the item that ends delivery or once the loop
/// stopped listening.
fn forward(receiver: EventReceiver) -> mpsc::UnboundedReceiver<Change> {
    let (sender, changes) = mpsc::unbounded_channel();
    let spawned = thread::Builder::new()
        .name("crabrandr-changes".to_owned())
        .spawn(move || {
            loop {
                match receiver.recv_timeout(FORWARD_CHECK) {
                    Ok(change) => {
                        let last = change.is_err();
                        if sender.send(change).is_err() || last {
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
        // The sender went with the closure: the loop sees delivery end and tries again.
        tracing::error!(%error, "cannot start the thread that watches the display");
    }
    changes
}

/// A look that is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Due {
    /// Whatever the setup: at start, after reconnecting, after a monitor came or went.
    Always,
    /// Only if the setup's fingerprint changed.
    IfSetupChanged,
}

impl Due {
    fn merge(self, other: Self) -> Self {
        if self == Self::Always || other == Self::Always {
            Self::Always
        } else {
            Self::IfSetupChanged
        }
    }
}

/// What a look leaves for the loop to do.
enum After {
    /// The look is done.
    Done,
    /// It could not be made now (a trial); it stays due.
    StillDue,
    /// The display cannot be reached: connect again.
    Reconnect,
}

/// An apply that failed and is to be tried again.
struct Retry {
    again: Again,
    /// How many tries were made.
    tries: usize,
    /// When the next one is due.
    at: Instant,
}

/// The match-and-apply loop. See the [module docs](self).
pub struct MatchLoop {
    applies: Applies,
    events: Events,
    config: MatchConfig,
    intake: Intake,
    /// The fingerprint of the setup last looked at.
    last: Option<Fingerprint>,
    /// Setups the next look applies nothing to: those the user settled on while paused,
    /// when a change had not settled yet at `resume`.
    spared: Vec<Fingerprint>,
    /// What was last logged about each setup that nothing is applied to, so each is said
    /// once.
    said: HashMap<Fingerprint, (Vec<String>, NoLayout)>,
    /// Setups whose chooser the user closed while they were on screen.
    dismissed: HashSet<Fingerprint>,
    /// The chooser of the setup last looked at, once that had one.
    shown: Option<chooser::Shown>,
    /// The chooser a pause or a trial holds back.
    held: Option<chooser::Held>,
    /// The apply that is to be tried again.
    retry: Option<Retry>,
    /// How many tries failed on setups that another one took the place of before the last
    /// try, and until when that counts.
    broken_off: HashMap<Fingerprint, (usize, Instant)>,
    /// Where every look is reported, in tests.
    looks: Option<mpsc::UnboundedSender<Look>>,
    /// Where every layout made outside the daemon that stayed is reported, in tests.
    externals: Option<mpsc::UnboundedSender<External>>,
}

impl MatchLoop {
    pub fn new(applies: Applies, events: Events, config: MatchConfig) -> Self {
        Self {
            applies,
            events,
            config,
            intake: Intake::Thread,
            last: None,
            spared: Vec::new(),
            said: HashMap::new(),
            dismissed: HashSet::new(),
            shown: None,
            held: None,
            retry: None,
            broken_off: HashMap::new(),
            looks: None,
            externals: None,
        }
    }

    /// Changes how the display's changes are taken in, and reports every look to `looks`.
    #[cfg(test)]
    pub(crate) fn observed(mut self, intake: Intake, looks: mpsc::UnboundedSender<Look>) -> Self {
        self.intake = intake;
        self.looks = Some(looks);
        self
    }

    /// Reports what became of every layout made outside the daemon that stayed.
    #[cfg(test)]
    pub(crate) fn externals(mut self, externals: mpsc::UnboundedSender<External>) -> Self {
        self.externals = Some(externals);
        self
    }

    /// Runs until the runtime stops.
    pub async fn run(mut self) {
        let mut backoff = Backoff::default();
        loop {
            let receiver = match self.applies.subscribe().await {
                Ok(receiver) => receiver,
                Err(error) => {
                    let wait = backoff.next();
                    tracing::warn!(%error, ?wait, "cannot watch the display; trying again");
                    tokio::time::sleep(wait).await;
                    continue;
                }
            };
            tracing::info!("watching the display");
            let started = Instant::now();
            self.watch(Changes::new(receiver, self.intake)).await;
            if started.elapsed() >= RETRY_MAX {
                backoff.reset();
            } else {
                // A subscription that ends at once must not spin: wait before the next.
                let wait = backoff.next();
                tracing::debug!(?wait, "waiting before watching the display again");
                tokio::time::sleep(wait).await;
            }
        }
    }

    /// Follows one subscription until it ends or the display cannot be reached.
    async fn watch(&mut self, mut changes: Changes) {
        let (queue, mut heard) = mpsc::channel(super::OUTBOUND_QUEUE);
        let kick = Arc::new(Notify::new());
        let mut subscription =
            self.events
                .subscribe_internal(LISTENER, queue.clone(), kick.clone());
        let mut debouncer = Debouncer::new(self.config.debounce);
        let mut plugged = false;
        // An event of the burst under way was seen while paused.
        let mut seen_paused = false;
        // A settled burst of layout changes to check for one made outside the daemon:
        // whether it was seen while paused.
        let mut check: Option<bool> = None;
        // A layout made outside the daemon, saved if it stays until then.
        let mut candidate: Option<(Screen, Instant)> = None;
        let mut due = Some(Due::Always);
        // Changes before this subscription are unknown (R-WM-2).
        self.applies.wm().changes_missed();
        loop {
            let mut interrupted = self.applies.paused() || self.applies.trial_running();
            if let Some(resumed) = self.applies.take_resumed() {
                interrupted = true;
                // What is on screen now was there while paused (R-DMN-5).
                self.applies
                    .note_resumed(resumed.owed, resumed.users.clone())
                    .await;
                if resumed.owed {
                    // Look at what the pause held back, a debounce period from now: a
                    // change made just before the resume settles first.
                    due = Some(due.map_or(Due::Always, |due| due.merge(Due::Always)));
                    debouncer.event(Instant::now().into_std());
                }
                if debouncer.deadline().is_some() {
                    self.spared = resumed.kept.into_iter().map(Fingerprint::new).collect();
                }
            }
            self.forget_laid_out();
            if let Some(retry) = &self.retry
                && (interrupted || self.applies.asked_since(&retry.again))
            {
                self.give_up().await;
            }
            if let Some(paused) = check
                && debouncer.deadline().is_none()
                && !self.applies.trial_running()
            {
                check = None;
                candidate =
                    self.applies.external_candidate(paused).await.map(|screen| {
                        (screen, Instant::now() + self.config.debounce.max(STAY_MIN))
                    });
                if candidate.is_some() && self.retry.is_some() {
                    tracing::info!("the layout was changed by hand; not trying again");
                    self.forget_retry();
                }
            }
            if let Some(look) = due
                && debouncer.deadline().is_none()
                && !self.applies.trial_running()
            {
                match self.look(look).await {
                    After::Done => due = None,
                    After::StillDue => {}
                    After::Reconnect => break,
                }
            }
            if due.is_some() && debouncer.deadline().is_none() {
                self.chooser_while_look_waits().await;
            }
            if due.is_none()
                && debouncer.deadline().is_none()
                && let Some(retry) = self.retry.take_if(|retry| retry.at <= Instant::now())
            {
                match self.try_again(retry).await {
                    After::Done => {}
                    // The setup changed, and may change back at once: look at what it
                    // settles as, which ends the tries or leaves them due.
                    After::StillDue => debouncer.event(Instant::now().into_std()),
                    After::Reconnect => break,
                }
            }
            if self.held.is_some()
                && due.is_none()
                && debouncer.deadline().is_none()
                && !self.applies.paused()
            {
                self.offer_held().await;
            }
            let deadline = debouncer.deadline().map(Instant::from_std);
            let stayed = candidate.as_ref().map(|(_, at)| *at);
            let again = self
                .retry
                .as_ref()
                .filter(|_| due.is_none() && deadline.is_none())
                .map(|retry| retry.at);
            tokio::select! {
                biased;
                // A trial that ended or a resume lets a look go ahead; other events only
                // wake it. `queue` is kept, so this never ends. It goes first: what the
                // daemon itself did (a resume, say) is taken in before the display's changes
                // that are waiting too, so a `resume` that came first is handled first.
                _ = heard.recv() => {}
                change = changes.next() => match change {
                    Some(Ok(event)) => {
                        tracing::debug!(?event, "the display changed");
                        // Before the debounce settles (R-WM-2).
                        self.applies.wm().setup_changed();
                        plugged |= matches!(
                            event,
                            BackendEvent::Connected(_) | BackendEvent::Disconnected(_)
                        );
                        seen_paused |= self.applies.paused();
                        // It did not stay.
                        candidate = None;
                        debouncer.event(Instant::now().into_std());
                        self.applies.display_changed().await;
                    }
                    Some(Err(error)) => {
                        tracing::warn!(%error, "the display's changes cannot be followed");
                        break;
                    }
                    None => {
                        tracing::warn!("the display's changes ended");
                        break;
                    }
                },
                () = lid::changed(&mut self.config.lid) => {
                    // A setup change like any other (R-PROF-3): the look compares
                    // fingerprints, which now hold the new lid state.
                    self.applies.wm().setup_changed();
                    debouncer.event(Instant::now().into_std());
                }
                // After the changes: with one waiting too, the chooser may have been closed
                // when its setup was gone already.
                by_user = chooser::ended(&mut self.shown) => {
                    let settled = due.is_none() && debouncer.deadline().is_none();
                    self.chooser_ended(by_user, settled);
                }
                () = sleep_until(deadline), if deadline.is_some() => {
                    if debouncer.poll(Instant::now().into_std()) {
                        let settled = if plugged { Due::Always } else { Due::IfSetupChanged };
                        // What a monitor that came or went leaves on screen is not the
                        // user's layout: no check, not even one still waiting.
                        check = if plugged {
                            None
                        } else {
                            Some(check.unwrap_or(false) || seen_paused)
                        };
                        plugged = false;
                        seen_paused = false;
                        due = Some(due.map_or(settled, |due| due.merge(settled)));
                    }
                }
                () = sleep_until(stayed), if stayed.is_some() => {
                    if let Some((screen, _)) = candidate.take() {
                        let external = self.applies.save_external(screen).await;
                        if let Some(externals) = &self.externals {
                            let _ = externals.send(external);
                        }
                    }
                }
                () = sleep_until(again), if again.is_some() => {}
                () = kick.notified() => {
                    // Fell behind on the daemon's events and was dropped: listen again, and
                    // look, as what it missed may have been waited for.
                    while heard.try_recv().is_ok() {}
                    subscription =
                        self.events.subscribe_internal(LISTENER, queue.clone(), kick.clone());
                    due = Some(due.map_or(Due::IfSetupChanged, |due| {
                        due.merge(Due::IfSetupChanged)
                    }));
                }
            }
        }
        self.events.unsubscribe(subscription);
        // The next subscription starts with a look.
        self.forget_retry();
    }

    /// The setup got a layout: it is news again when it next gets none, and a chooser held
    /// back for it is not wanted any more.
    fn had_layout(&mut self, setup: &Fingerprint) {
        self.said.remove(setup);
        self.broken_off.remove(setup);
        self.forget_dismissed(setup);
        self.held.take_if(|held| held.setup == *setup);
        if self
            .retry
            .as_ref()
            .is_some_and(|retry| retry.again.setup() == setup)
        {
            self.forget_retry();
        }
    }

    /// Makes no other try, and says nothing: something else took the place of the apply.
    fn forget_retry(&mut self) {
        self.retry = None;
        self.applies.wm().hold_restore(false);
    }

    /// Makes no other try of the apply: it failed for good, which is told now, and the setup
    /// gets the chooser (SPEC §7 case 5), unless a client gave it a layout or it is gone.
    async fn give_up(&mut self) {
        let Some(Retry { again, tries, .. }) = self.retry.take() else {
            return;
        };
        self.applies.wm().hold_restore(false);
        if self.last.as_ref() != Some(again.setup()) {
            return;
        }
        let error = again.error().clone();
        if self.applies.tell_failed(again).await {
            tracing::warn!(%error, tries, "the layout of the setup could not be applied");
            self.offer_chooser(true);
        }
    }

    /// Ends the tries, as `setup` took the place of theirs, but keeps their number in case
    /// that one comes back. [`take_in`](Self::take_in) lets the restores of the window
    /// manager's state go, unless the apply for `setup` failed and is to be tried again too.
    fn break_off(&mut self, setup: &Fingerprint) {
        let now = Instant::now();
        self.broken_off.retain(|_, (_, until)| *until > now);
        if let Some(retry) = self.retry.take_if(|retry| retry.again.setup() != setup) {
            self.broken_off
                .insert(retry.again.setup().clone(), (retry.tries, now + COUNT_KEPT));
        }
    }

    /// How many tries failed on `setup` before another one took its place for a while.
    fn made_before(&self, setup: &Fingerprint) -> usize {
        self.broken_off
            .get(setup)
            .filter(|(_, until)| *until > Instant::now())
            .map_or(0, |(tries, _)| *tries)
    }

    /// Makes the next try of the apply of `retry`. [`After::StillDue`] if the setup changed:
    /// the try waits for a look at it.
    async fn try_again(&mut self, retry: Retry) -> After {
        let again = Automatic::Again(Box::new(retry.again.clone()));
        let attempt = self.applies.apply_automatic(again).await;
        let mut after = After::Done;
        match &attempt.result {
            // This try applied nothing, so what there is to tell is the failure before it.
            Err(
                AutoApplyError::Asked
                | AutoApplyError::ScreenUnknown
                | AutoApplyError::Engine(
                    EngineError::NotStarted
                    | EngineError::TrialInProgress
                    | EngineError::Query(_)
                    | EngineError::Setup(_)
                    | EngineError::Source(_),
                ),
            ) => {
                if let Err(why) = &attempt.result {
                    tracing::info!("no other try: {why}");
                }
                self.retry = Some(retry);
                self.give_up().await;
            }
            Err(why @ AutoApplyError::ScreenChanged) => {
                tracing::info!("{why}");
                self.forget_retry();
            }
            // It changed right before the try. `last` stays the setup of the apply, so the
            // look finds the change however it is reported.
            Err(AutoApplyError::SetupChanged)
            | Ok(Matched::SetupChanged { .. } | Matched::SetupChangedBeforePreset { .. }) => {
                tracing::info!("the setup changed before the next try");
                self.retry = Some(retry);
                after = After::StillDue;
            }
            _ => return self.take_in(attempt, retry.tries + 1).await,
        }
        if let Some(looks) = &self.looks {
            let _ = looks.send(attempt.result);
        }
        after
    }

    /// The try number `tries` of an apply failed: arranges for the next one, or gives up
    /// after the last.
    async fn failed_try(&mut self, again: Again, tries: usize) {
        let wait = RETRY_WAITS.get(tries - 1).filter(|_| again.possible());
        let of = RETRY_WAITS.len() + 1;
        let error = again.error();
        // From here on the retry has the count, or the failure is told.
        self.broken_off.remove(again.setup());
        match wait {
            Some(wait) => {
                tracing::warn!(%error, "try {tries} of {of} failed; trying again in {wait:?}");
            }
            None => tracing::warn!(%error, "try {tries} of {of} failed; not trying again"),
        }
        self.retry = Some(Retry {
            again,
            tries,
            at: Instant::now() + wait.copied().unwrap_or_default(),
        });
        if wait.is_none() {
            self.give_up().await;
        }
    }

    /// [`had_layout`](Self::had_layout) for what the user applied: no look tells of it.
    fn forget_laid_out(&mut self) {
        for setup in self.applies.take_laid_out() {
            self.had_layout(&setup);
        }
    }

    /// Looks at the setup and applies its profile if needed.
    async fn look(&mut self, due: Due) -> After {
        let mut unchanged_from = self.spared.clone();
        if due == Due::IfSetupChanged {
            unchanged_from.extend(self.last.clone());
        }
        let pending = self.retry.as_ref().map(|r| Box::new(r.again.clone()));
        let mut attempt = self
            .applies
            .apply_automatic(Automatic::Matching {
                unchanged_from,
                note_screen: due == Due::Always,
                pending,
            })
            .await;
        if matches!(attempt.result, Ok(Matched::SameSetup))
            && let Some(again) = attempt.again.take()
            && let Some(retry) = &mut self.retry
        {
            retry.again = again;
        }
        let made = attempt.setup.as_ref().map_or(0, |setup| {
            self.break_off(setup);
            self.made_before(setup)
        });
        self.take_in(attempt, made + 1).await
    }

    /// Takes in what a look, or the try number `tries` of its apply, found and did.
    async fn take_in(&mut self, mut attempt: AutoApplied, tries: usize) -> After {
        let again = attempt.again.take();
        // Whatever became of this setup takes the place of an apply still to be tried again.
        // Not a look that applied nothing as the setup is the same, or that could not.
        let same = self.retry.as_ref().is_some_and(|retry| {
            attempt
                .setup
                .as_ref()
                .is_none_or(|s| s == retry.again.setup())
        });
        let nothing_done = matches!(
            attempt.result,
            Ok(Matched::SameSetup)
                | Err(AutoApplyError::Engine(
                    EngineError::NotStarted
                        | EngineError::TrialInProgress
                        | EngineError::Query(_)
                        | EngineError::Setup(_)
                        | EngineError::Source(_)
                ))
        );
        if again.is_none() && !(same && nothing_done) {
            self.forget_retry();
        }
        if tries > 1 && matches!(attempt.result, Ok(Matched::Applied { .. })) {
            tracing::info!("try {tries} of {} worked", RETRY_WAITS.len() + 1);
        }
        if let Some(setup) = attempt.setup {
            self.last = Some(setup);
            self.chooser_after_look();
        }
        // A setup that got a layout is news again when it next gets none.
        self.forget_laid_out();
        if let Ok(
            Matched::Applied { .. } | Matched::AlreadyShown { .. } | Matched::PresetShown { .. },
        ) = &attempt.result
            && let Some(setup) = self.last.clone()
        {
            self.had_layout(&setup);
        }
        let after = match &attempt.result {
            Ok(Matched::Applied { profile, .. }) => {
                match profile {
                    Some(profile) => tracing::info!(%profile, "applied the profile of the setup"),
                    None => tracing::info!("no profile for this setup; applied the preset"),
                }
                After::Done
            }
            Ok(Matched::AlreadyShown { profile }) => {
                tracing::info!(%profile, "the profile of the setup is on screen already");
                After::Done
            }
            Ok(Matched::PresetShown { preset }) => {
                tracing::info!(%preset, "no profile; the preset's layout is on screen already");
                After::Done
            }
            Ok(Matched::Unknown {
                unreadable,
                fallback,
            }) => {
                let offer = match fallback {
                    NoLayout::NoChooser => self.offer_chooser(false),
                    _ => Offer::None,
                };
                let said = (unreadable.clone(), fallback.clone());
                if self.last.clone().is_none_or(|setup| {
                    self.said.insert(setup, said.clone()).as_ref() != Some(&said)
                }) {
                    log_unknown(attempt.unavailable, unreadable, fallback, offer);
                }
                After::Done
            }
            Ok(Matched::SameSetup) => After::Done,
            Ok(Matched::SetupChanged { profile }) => {
                // `last` is the setup before the change, so the change, once settled,
                // leads to another look however the display reports it.
                tracing::info!(%profile, "the setup changed before its profile was applied");
                After::Done
            }
            Ok(Matched::SetupChangedBeforePreset { preset }) => {
                tracing::info!(%preset, "the setup changed before the preset was applied");
                After::Done
            }
            Err(AutoApplyError::Engine(EngineError::TrialInProgress)) => After::StillDue,
            Err(AutoApplyError::Engine(EngineError::NotStarted)) => {
                // Paused: the pause state notes whether resuming owes this look.
                After::Done
            }
            Err(AutoApplyError::NoDisplay(_)) => After::Reconnect,
            // Only for another try, which deals with them.
            Err(
                AutoApplyError::Asked
                | AutoApplyError::ScreenChanged
                | AutoApplyError::SetupChanged
                | AutoApplyError::ScreenUnknown,
            ) => After::Done,
            // Tried again below, or given up.
            Err(AutoApplyError::Engine(_)) if again.is_some() => After::Done,
            Err(AutoApplyError::Engine(error)) => {
                // Logged, and announced (`apply_failed`) if an apply was started, by the
                // apply path. Looked at again on the next setup change, not before.
                if super::applies::connection_lost(error) {
                    After::Reconnect
                } else {
                    // The profile of the setup failed to apply (no preset is applied
                    // where a chooser is wanted).
                    if matches!(
                        error,
                        EngineError::Apply { .. }
                            | EngineError::Resolve(_)
                            | EngineError::Journal(_)
                    ) {
                        if let Some(setup) = &self.last {
                            self.broken_off.remove(setup);
                        }
                        self.offer_chooser(true);
                    }
                    After::Done
                }
            }
        };
        // A profile may be active now, though nothing was applied. Until the first look
        // that is done, the window manager task restores nothing.
        if matches!(after, After::Done) {
            self.spared.clear();
            self.applies.wm().looked(self.last.as_ref());
        }
        if let Some(again) = again {
            self.failed_try(again, tries).await;
        }
        if let Some(looks) = &self.looks {
            let _ = looks.send(attempt.result);
        }
        after
    }
}

/// The one line about a setup that no layout is applied to: it has no profile, or, with
/// `unavailable`, one that asks for a mode that is not offered.
fn log_unknown(unavailable: bool, unreadable: &[String], fallback: &NoLayout, offer: Offer) {
    let subject = if unavailable {
        "the profile of this setup cannot be used"
    } else {
        "no profile for this setup"
    };
    let why = match fallback {
        NoLayout::Nothing | NoLayout::UnreadableProfiles => String::new(),
        NoLayout::NoChooser => match offer {
            Offer::Opened => " (opened the chooser)",
            Offer::Held => " (the chooser waits for `resume`)",
            Offer::Trial => " (the chooser waits for the trial to end)",
            Offer::Had | Offer::Dismissed => "",
            Offer::None => " (the daemon cannot open the chooser)",
        }
        .to_owned(),
        NoLayout::PresetRefused { preset, error } => {
            format!(" (the preset `{preset}` cannot be used: {error})")
        }
    };
    if !unreadable.is_empty() {
        let files: Vec<String> = unreadable
            .iter()
            .map(|name| format!("{name}.toml"))
            .collect();
        tracing::warn!(
            ?files,
            "{subject}, and some profile files cannot be read; nothing applied{why}"
        );
    } else if matches!(fallback, NoLayout::PresetRefused { .. }) {
        tracing::warn!("{subject}; nothing applied{why}");
    } else {
        tracing::info!("{subject}; nothing applied{why}");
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
