//! Lid changes for the match-and-apply loop (R-PROF-3): closing or opening the lid often
//! produces no RandR event, so a thread waits on the lid source and wakes the loop, which
//! debounces the change like one of the display's.
//!
//! It only says *that* the lid changed. The reading that is fingerprinted is read anew by
//! every look ([`ReadLid`](super::ReadLid)), so a lid that flaps within the debounce period
//! ends as whatever it is once quiet.

use std::{
    thread,
    time::{Duration, Instant},
};

use crabrandr_core::lid::{LidError, LidSource};
use tokio::sync::watch;

use super::{
    ReadLid,
    matching::{Backoff, RETRY_MAX},
};

/// Holds a new value after every lid change; changes not yet taken are one. It closes when
/// the source will report no more.
pub type LidChanges = watch::Receiver<()>;

/// Starts watching the lid. `None` when there is nothing to watch: `lid_aware = false`
/// (`source` is then not even called), or no thread for it.
///
/// `source` opens the lid source on the watcher's own thread and is called again, with
/// growing waits, until it succeeds: a logind that hangs or is not up yet when the daemon
/// starts must not leave the lid unwatched until a restart. A change may have gone unseen
/// meanwhile, so the loop is told of one as soon as the source is open.
pub fn watch_lid<S: LidSource + 'static>(
    lid_aware: bool,
    mut source: impl FnMut() -> Result<S, LidError> + Send + 'static,
) -> Option<LidChanges> {
    if !lid_aware {
        return None;
    }
    let (sender, changes) = watch::channel(());
    let spawned = thread::Builder::new()
        .name("crabrandr-lid".to_owned())
        .spawn(move || {
            let mut backoff = Backoff::default();
            let mut late = false;
            let mut source = loop {
                match source() {
                    Ok(source) => break source,
                    Err(error) => {
                        late = true;
                        let wait = backoff.next();
                        tracing::info!(%error, ?wait, "lid changes are not watched yet");
                        thread::sleep(wait);
                        if sender.is_closed() {
                            return;
                        }
                    }
                }
            };
            if late && sender.send(()).is_err() {
                return;
            }
            backoff.reset();
            loop {
                match source.wait_for_change() {
                    Ok(reading) => {
                        tracing::debug!(?reading, "the lid changed");
                        backoff.reset();
                        if sender.send(()).is_err() {
                            return;
                        }
                    }
                    Err(LidError::Stopped) => {
                        tracing::debug!("the lid source reports no more changes");
                        return;
                    }
                    Err(error) => {
                        let wait = backoff.next();
                        tracing::warn!(%error, ?wait, "cannot watch the lid; trying again");
                        thread::sleep(wait);
                    }
                }
            }
        });
    match spawned {
        Ok(_) => Some(changes),
        Err(error) => {
            tracing::error!(%error, "cannot start the thread that watches the lid");
            None
        }
    }
}

/// How the daemon reads the lid (R-PROF-3): from `connect`'s source, opened now and, while
/// that fails (no logind, or one that hangs at start), tried again at most every
/// [`RETRY_MAX`] at a read, so a lid that was not there at start is read once it is. Until
/// then the lid is unknown.
pub fn lid_reader<S: LidSource + Send + 'static>(
    connect: impl FnMut() -> Result<S, LidError> + Send + 'static,
) -> ReadLid {
    lid_reader_every(connect, RETRY_MAX)
}

fn lid_reader_every<S: LidSource + Send + 'static>(
    mut connect: impl FnMut() -> Result<S, LidError> + Send + 'static,
    every: Duration,
) -> ReadLid {
    let mut source = connect().ok();
    let mut tried = Instant::now();
    Box::new(move || {
        if source.is_none() && tried.elapsed() >= every {
            source = connect().ok();
            tried = Instant::now();
        }
        source.as_ref().and_then(|source| source.current().ok())
    })
}

/// Waits for the next lid change. Without one to come it waits for ever.
pub(super) async fn changed(changes: &mut Option<LidChanges>) {
    if let Some(receiver) = changes
        && receiver.changed().await.is_ok()
    {
        return;
    }
    *changes = None;
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    use crabrandr_core::lid::{LidReading, LidState};

    use super::*;

    const OPEN: LidReading = LidReading::Lid(LidState::Open);

    struct Source;

    impl LidSource for Source {
        fn current(&self) -> Result<LidReading, LidError> {
            Ok(OPEN)
        }

        fn wait_for_change(&mut self) -> Result<LidReading, LidError> {
            Err(LidError::Stopped)
        }
    }

    /// A `connect` that fails until its `tries`th call.
    fn connect_on(
        tries: usize,
        calls: &Arc<AtomicUsize>,
    ) -> impl FnMut() -> Result<Source, LidError> + Send + 'static + use<> {
        let calls = calls.clone();
        move || {
            if calls.fetch_add(1, SeqCst) + 1 < tries {
                Err(LidError::Unavailable("logind hangs".to_owned()))
            } else {
                Ok(Source)
            }
        }
    }

    #[test]
    fn a_lid_that_was_not_there_at_start_is_read_once_it_is() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut read = lid_reader_every(connect_on(2, &calls), Duration::ZERO);
        assert_eq!(calls.load(SeqCst), 1, "tried at start");
        assert_eq!(read(), Some(OPEN), "the second try connects");
        assert_eq!(read(), Some(OPEN));
        assert_eq!(calls.load(SeqCst), 2, "no more tries once connected");
    }

    #[test]
    fn a_lid_that_is_missing_is_not_tried_for_at_every_read() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut read = lid_reader(connect_on(usize::MAX, &calls));
        assert_eq!((read(), read(), read()), (None, None, None));
        assert_eq!(calls.load(SeqCst), 1);
    }

    #[test]
    fn a_lid_source_that_is_late_is_watched_and_the_loop_told() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut changes = watch_lid(true, connect_on(2, &calls)).expect("watched");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let told = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), changes.changed()).await
        });
        assert!(matches!(told, Ok(Ok(()))), "the loop was not told");
        assert_eq!(calls.load(SeqCst), 2);
    }
}
