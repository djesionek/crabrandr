//! How the window learns that a daemon started or stopped while it is open: it asks every
//! [`EVERY`] where an apply would go, on a thread of its own, and reports only an answer
//! that differs from the one before. Nothing is redrawn while nothing changes, and every
//! apply still looks for itself ([`crate::session`]).

use std::{sync::Arc, thread, time::Duration};

use iced::{
    Subscription,
    futures::{Stream, channel::mpsc as stream},
};

use crate::{follow::Source, session::Mode, session::Session};

/// How often the daemon is looked for.
pub const EVERY: Duration = Duration::from_secs(2);

/// What is found: where applies go, or why that cannot be told.
pub type Found = Result<Mode, String>;

/// [`states`] as the window subscribes to it.
pub fn subscription(source: &Source) -> Subscription<Found> {
    // The function tells it apart from the subscription of [`crate::follow`].
    Subscription::run_with(source.clone(), |source| {
        states(Arc::clone(&source.0), EVERY)
    })
}

/// What is found each time it differs from the time before, the first time too, until the
/// stream is dropped.
pub(crate) fn states(
    session: Arc<Session>,
    every: Duration,
) -> impl Stream<Item = Found> + Send + 'static {
    let (out, found) = stream::unbounded();
    let spawned = thread::Builder::new()
        .name("crabrandr-daemon".into())
        .spawn({
            let out = out.clone();
            move || {
                let mut last = None;
                while !out.is_closed() {
                    let now = session.mode().map_err(|error| format!("{error:#}"));
                    if last.as_ref() != Some(&now) {
                        if out.unbounded_send(now.clone()).is_err() {
                            return;
                        }
                        last = Some(now);
                    }
                    thread::sleep(every);
                }
            }
        });
    if let Err(error) = spawned {
        let _ = out.unbounded_send(Err(format!("cannot start a thread: {error}")));
    }
    found
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use iced::futures::{FutureExt, StreamExt};

    use super::*;
    use crate::session::tests::{fake_daemon, harness};

    /// The next answer, or `None` when none comes within a second.
    fn next(found: &mut (impl Stream<Item = Found> + Unpin)) -> Option<Found> {
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until {
            if let Some(found) = found.next().now_or_never() {
                return found;
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn a_daemon_that_starts_and_stops_is_reported_once_each() {
        let h = harness();
        let socket = h.session.socket.clone().unwrap();
        let mut found = Box::pin(states(Arc::new(h.session), Duration::from_millis(20)));
        assert_eq!(next(&mut found), Some(Ok(Mode::Direct)));
        assert_eq!(next(&mut found), None, "the same again is not reported");

        fake_daemon(&socket, None);
        assert_eq!(next(&mut found), Some(Ok(Mode::Daemon)));

        // Stopped: nothing answers on its socket any more.
        std::fs::remove_file(&socket).unwrap();
        assert_eq!(next(&mut found), Some(Ok(Mode::Direct)));
    }
}
