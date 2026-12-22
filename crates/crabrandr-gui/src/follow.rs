//! How the window learns that the display changed while it is open (R-GUI-8).
//!
//! The source is the display system's own change events (RandR on X11, R-X11-4), on a
//! connection of its own, with or without a daemon: they report every change, made by the
//! daemon, by another program or by plugging a monitor in or out, and they are what the
//! daemon itself follows. Nothing is polled: the thread waits for events, and wakes once
//! every [`CHECK`] only to notice that the window has gone.
//!
//! A burst of events, such as a dock coming or going, is reported once, after
//! [`SETTLE`] without another event (at most [`SETTLE_AT_MOST`] after the first). What
//! changed is not said here: the window reads the monitors again.
//!
//! Each time the events are subscribed to, a change is reported at once, as one may have
//! been missed: at the start, between the window's first reading and the subscription;
//! after a failure, while nothing was followed. When the events cannot be had, or stop,
//! that is reported and they are subscribed to again after [`RETRY`].

use std::{
    sync::{Arc, mpsc::RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use crabrandr_core::backend::EventReceiver;
use iced::{
    Subscription,
    futures::{Stream, channel::mpsc as stream},
};

use crate::session::Session;

/// How long a burst of events must have been quiet before it is reported.
pub const SETTLE: Duration = Duration::from_millis(300);
/// The longest a burst that does not end is held back.
pub const SETTLE_AT_MOST: Duration = Duration::from_secs(2);
/// How often the waiting thread looks whether the window is still there.
pub const CHECK: Duration = Duration::from_secs(1);
/// How long after a failure the events are subscribed to again.
pub const RETRY: Duration = Duration::from_secs(5);

/// What the window is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The events are being received: at the start and after a failure.
    Following,
    /// Something changed: read the monitors again.
    Changed,
    /// The events cannot be had or stopped; why. They are tried again after [`RETRY`].
    Failed(String),
}

/// Where the window's subscription gets the events from: one per window, so every
/// value is the same subscription to iced.
#[derive(Clone)]
pub struct Source(pub Arc<Session>);

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("follow::Source")
    }
}

impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        "crabrandr-follow".hash(state);
    }
}

/// [`changes`] as the window subscribes to it.
pub fn subscription(source: &Source) -> Subscription<Event> {
    Subscription::run_with(source.clone(), |source| changes(Arc::clone(&source.0)))
}

/// The events of the display, on a thread of its own, until the stream is dropped.
pub fn changes(session: Arc<Session>) -> impl Stream<Item = Event> + Send + 'static {
    changes_every(session, RETRY)
}

/// [`changes`] that tries again `retry` after a failure.
pub(crate) fn changes_every(
    session: Arc<Session>,
    retry: Duration,
) -> impl Stream<Item = Event> + Send + 'static {
    let (out, events) = stream::unbounded();
    let spawned = thread::Builder::new()
        .name("crabrandr-follow".into())
        .spawn({
            let out = out.clone();
            move || run(&session, &out, retry)
        });
    if let Err(error) = spawned {
        let _ = out.unbounded_send(Event::Failed(format!("cannot start a thread: {error}")));
    }
    events
}

type Out = stream::UnboundedSender<Event>;

/// Sends `event`; `false` when the window no longer listens.
fn send(out: &Out, event: Event) -> bool {
    out.unbounded_send(event).is_ok()
}

fn run(session: &Session, out: &Out, retry: Duration) {
    loop {
        let why = match subscribe(session) {
            Ok(receiver) => {
                if !send(out, Event::Following) {
                    return;
                }
                // Whatever changed while nothing was followed: before the first
                // subscription, since the window read the monitors; after a failure, since
                // the events stopped.
                if !send(out, Event::Changed) {
                    return;
                }
                match deliver(&receiver, out) {
                    Some(why) => why,
                    None => return,
                }
            }
            Err(why) => why,
        };
        if !send(out, Event::Failed(why)) || !pause(out, retry) {
            return;
        }
    }
}

fn subscribe(session: &Session) -> Result<EventReceiver, String> {
    let backend = (session.connect)().map_err(|error| format!("{error:#}"))?;
    backend.subscribe().map_err(|error| error.to_string())
}

/// Waits `time`; `false` when the window went meanwhile.
fn pause(out: &Out, time: Duration) -> bool {
    let until = Instant::now() + time;
    loop {
        if out.is_closed() {
            return false;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        thread::sleep(left.min(CHECK));
    }
}

/// Reports bursts of events until they stop (why) or the window goes (`None`).
fn deliver(receiver: &EventReceiver, out: &Out) -> Option<String> {
    loop {
        match receiver.recv_timeout(CHECK) {
            Ok(Ok(_)) => {
                let ended = settle(receiver);
                if !send(out, Event::Changed) {
                    return None;
                }
                if let Some(why) = ended {
                    return Some(why);
                }
            }
            Ok(Err(error)) => return Some(error.to_string()),
            Err(RecvTimeoutError::Timeout) if out.is_closed() => return None,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Some(ENDED.to_owned()),
        }
    }
}

/// Said when the events stop without a reason.
const ENDED: &str = "the display's events ended";

/// Waits for a burst to end; why the events stopped, if they did meanwhile.
fn settle(receiver: &EventReceiver) -> Option<String> {
    let until = Instant::now() + SETTLE_AT_MOST;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        match receiver.recv_timeout(SETTLE.min(left)) {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => return Some(error.to_string()),
            Err(RecvTimeoutError::Timeout) => return None,
            Err(RecvTimeoutError::Disconnected) => return Some(ENDED.to_owned()),
        }
    }
}

#[cfg(test)]
mod tests;
