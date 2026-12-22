//! Lid changes for the match-and-apply loop (R-PROF-3): closing or opening the lid often
//! produces no RandR event, so a thread waits on the lid source and wakes the loop, which
//! debounces the change like one of the display's.
//!
//! It only says *that* the lid changed. The reading that is fingerprinted is read anew by
//! every look ([`ReadLid`](super::ReadLid)), so a lid that flaps within the debounce period
//! ends as whatever it is once quiet.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crabrandr_core::lid::{LidError, LidSource};
use tokio::sync::watch;

use super::{
    ReadLid,
    matching::{Backoff, RETRY_MAX},
};

/// The wait before a nudged read tries to connect again, after the first such try failed;
/// doubled up to [`RETRY_MAX`]. Short of the default debounce, so the look that follows the
/// notification tries again.
const NUDGE_RETRY_FIRST: Duration = Duration::from_millis(100);

/// Tells the lid reader that the watcher's source has just opened, so the reader opens its
/// own at the next read instead of up to [`RETRY_MAX`] later: the loop, told of a change, must
/// not read the lid as unknown. It holds until a read has succeeded, however many fail
/// first; the tries to connect it brings forward back off, so a logind that never answers
/// this reader is not asked at every read. Clones share it.
#[derive(Clone, Debug, Default)]
pub struct LidNudge(Arc<AtomicBool>);

impl LidNudge {
    fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn clear(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Holds a new value after every lid change; changes not yet taken are one. It closes when
/// the source will report no more.
pub type LidChanges = watch::Receiver<()>;

/// Starts watching the lid. `None` when there is nothing to watch: `lid_aware = false`
/// (`source` is then not even called), or no thread for it.
///
/// `source` opens the lid source on the watcher's own thread and is called again, with
/// growing waits, until it succeeds: a logind that hangs or is not up yet when the daemon
/// starts must not leave the lid unwatched until a restart. A change may have gone unseen
/// meanwhile, so the loop is told of one as soon as the source is open, after `nudge` has
/// told the lid reader (see [`lid_reader`]) to try again at once.
pub fn watch_lid<S: LidSource + 'static>(
    lid_aware: bool,
    mut source: impl FnMut() -> Result<S, LidError> + Send + 'static,
    nudge: LidNudge,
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
                        let first = !late;
                        late = true;
                        let wait = backoff.next();
                        // Once at info: with no logind at all this goes on for ever.
                        if !first {
                            tracing::debug!(%error, ?wait, "lid changes are not watched yet");
                        } else {
                            tracing::info!(%error, ?wait, "lid changes are not watched yet");
                        }
                        thread::sleep(wait);
                        if sender.is_closed() {
                            return;
                        }
                    }
                }
            };
            if late {
                nudge.set();
                if sender.send(()).is_err() {
                    return;
                }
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
/// [`RETRY_MAX`] at a read, or at once when `nudge` says the watcher's source has opened, so
/// a lid that was not there at start is read once it is. Until then the lid is unknown.
pub fn lid_reader<S: LidSource + Send + 'static>(
    connect: impl FnMut() -> Result<S, LidError> + Send + 'static,
    nudge: LidNudge,
) -> ReadLid {
    lid_reader_every(connect, RETRY_MAX, nudge)
}

fn lid_reader_every<S: LidSource + Send + 'static>(
    mut connect: impl FnMut() -> Result<S, LidError> + Send + 'static,
    every: Duration,
    nudge: LidNudge,
) -> ReadLid {
    let mut source = connect().ok();
    let mut tried = Instant::now();
    // How long the next nudged try waits after the last one; the first goes at once.
    let mut nudged_wait = Duration::ZERO;
    Box::new(move || {
        if source.is_none()
            && (tried.elapsed() >= every || (nudge.is_set() && tried.elapsed() >= nudged_wait))
        {
            source = connect().ok();
            tried = Instant::now();
            if source.is_none() && nudge.is_set() {
                nudged_wait = (nudged_wait * 2).clamp(NUDGE_RETRY_FIRST, RETRY_MAX);
            }
        }
        let reading = source.as_ref().and_then(|source| source.current().ok());
        // Sticky: a read that fails does not use up the nudge.
        if reading.is_some() {
            nudge.clear();
        }
        reading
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
        let mut read = lid_reader_every(connect_on(2, &calls), Duration::ZERO, LidNudge::default());
        assert_eq!(calls.load(SeqCst), 1, "tried at start");
        assert_eq!(read(), Some(OPEN), "the second try connects");
        assert_eq!(read(), Some(OPEN));
        assert_eq!(calls.load(SeqCst), 2, "no more tries once connected");
    }

    #[test]
    fn a_lid_that_is_missing_is_not_tried_for_at_every_read() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut read = lid_reader(connect_on(usize::MAX, &calls), LidNudge::default());
        assert_eq!((read(), read(), read()), (None, None, None));
        assert_eq!(calls.load(SeqCst), 1);
    }

    #[test]
    fn a_lid_source_that_is_late_is_watched_and_the_loop_told() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut changes =
            watch_lid(true, connect_on(2, &calls), LidNudge::default()).expect("watched");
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

    #[test]
    fn a_nudge_holds_until_a_try_has_opened_the_source() {
        let calls = Arc::new(AtomicUsize::new(0));
        let nudge = LidNudge::default();
        // Fails at start and at the first nudged read.
        let mut read = lid_reader(connect_on(3, &calls), nudge.clone());
        nudge.set();
        assert_eq!(read(), None, "the nudged read fails");
        std::thread::sleep(NUDGE_RETRY_FIRST);
        assert_eq!(
            read(),
            Some(OPEN),
            "the nudge was not used up by the failed read"
        );
        assert_eq!(calls.load(SeqCst), 3);
        assert!(!nudge.is_set());
    }

    /// A source whose first reading fails.
    struct Flaky(Arc<AtomicUsize>);

    impl LidSource for Flaky {
        fn current(&self) -> Result<LidReading, LidError> {
            match self.0.fetch_add(1, SeqCst) {
                0 => Err(LidError::Unavailable("not yet".to_owned())),
                _ => Ok(OPEN),
            }
        }

        fn wait_for_change(&mut self) -> Result<LidReading, LidError> {
            Err(LidError::Stopped)
        }
    }

    #[test]
    fn a_nudge_holds_until_a_read_succeeds() {
        let reads = Arc::new(AtomicUsize::new(0));
        let nudge = LidNudge::default();
        let mut read = lid_reader(move || Ok(Flaky(reads.clone())), nudge.clone());
        nudge.set();
        assert_eq!(read(), None, "the source is open, its reading fails");
        assert!(nudge.is_set());
        assert_eq!(read(), Some(OPEN));
        assert!(!nudge.is_set());
    }

    #[test]
    fn a_nudged_reader_backs_off_from_a_logind_that_never_answers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let nudge = LidNudge::default();
        let mut read = lid_reader(connect_on(usize::MAX, &calls), nudge.clone());
        nudge.set();
        let started = Instant::now();
        while started.elapsed() < NUDGE_RETRY_FIRST * 4 {
            assert_eq!(read(), None);
        }
        // One at start, one at once, then after 100 ms, 200 ms, 400 ms...: as many as fit
        // in the time that passed, which a slow machine makes longer.
        let passed = started.elapsed().as_secs_f64() / NUDGE_RETRY_FIRST.as_secs_f64();
        let most = 2 + (passed + 1.0).log2().floor() as usize;
        let tried = calls.load(SeqCst);
        assert!(tried <= most, "{tried} tries, at most {most} expected");
        assert!(tried >= 3, "it goes on trying: {tried} tries");
    }

    #[test]
    fn the_read_after_the_late_notification_is_some() {
        let calls = Arc::new(AtomicUsize::new(0));
        let nudge = LidNudge::default();
        // The reader's own source answers from its second try; the watcher's from its first
        // late one. The reader's long wait must not hide the lid from the loop.
        let reader_calls = Arc::new(AtomicUsize::new(0));
        let mut read = lid_reader(connect_on(2, &reader_calls), nudge.clone());
        assert_eq!(read(), None, "logind is not up at start");
        let mut changes = watch_lid(true, connect_on(2, &calls), nudge).expect("watched");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let told = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), changes.changed()).await
        });
        assert!(matches!(told, Ok(Ok(()))), "the loop was not told");
        assert_eq!(read(), Some(OPEN), "the look after the notification");
    }
}
