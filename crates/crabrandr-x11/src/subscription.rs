//! The event subscription (R-X11-4): its own X connection, read on its own thread.
//!
//! The thread sleeps until the connection has something to read (R-Q-1). Dropping the
//! [`EventReceiver`] wakes it through a socket it waits on beside the connection; it then
//! closes the connection by dropping it. It waits with a timeout only while a re-read is
//! due. What an event means is decided in [`events`]; the loop here only moves events and
//! re-reads the outputs when asked to.
//!
//! A re-read that fails is tried again after a delay that doubles each time, starting at
//! [`REREAD`]'s first delay. After [`REREAD`]'s attempts in a row have failed, the
//! subscription can no longer tell what changed: it sends the last failure as an `Err`
//! item and ends.

use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crabrandr_core::backend::{BackendError, BackendEvent, EventReceiver};
use rustix::event::{PollFd, PollFlags, Timespec};
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::ConnectionExt as _;

use crate::backend::{ATTEMPTS, Read, X11Backend, lost};
use crate::events::{self, Outputs};

/// How failed re-reads are retried: 100, 200, 400, 800 and 1600 ms apart, so the
/// subscription gives up after about three seconds of failures in a row.
const REREAD: Backoff = Backoff {
    first: Duration::from_millis(100),
    attempts: 6,
};

/// Retries with a doubling delay.
#[derive(Debug, Clone, Copy)]
struct Backoff {
    /// The delay after the first failure.
    first: Duration,
    /// How many failures in a row end the retries.
    attempts: u32,
}

/// The notifications the subscription selects.
fn notify_mask() -> randr::NotifyMask {
    randr::NotifyMask::SCREEN_CHANGE
        | randr::NotifyMask::CRTC_CHANGE
        | randr::NotifyMask::OUTPUT_CHANGE
        | randr::NotifyMask::OUTPUT_PROPERTY
        | randr::NotifyMask::RESOURCE_CHANGE
}

/// Where the thread gets its events and outputs from: the X server, or a script in tests.
trait Source: Send + 'static {
    /// The next event received so far, without waiting.
    fn next_event(&mut self) -> Result<Option<Event>, BackendError>;

    /// Waits until there is more to read, `wake` can be read, or `timeout` has passed, if
    /// there is one.
    fn wait(&mut self, wake: &UnixStream, timeout: Option<Duration>) -> Result<(), BackendError>;

    /// Reads every output again. [`BackendError::Request`] when this read failed, as when
    /// the configuration changed under it or an output vanished mid-read: worth another
    /// try. [`BackendError::ConnectionLost`] ends the subscription.
    fn read_outputs(&mut self) -> Result<Outputs, BackendError>;
}

/// Starts a subscription on `backend`, a connection of its own: selects the RandR
/// notifications, reads the outputs, and hands both to a new thread.
///
/// Notifications are selected before the outputs are read, so no change in between goes
/// unreported. It may be reported as something milder than it was: a monitor plugged in
/// between the two is already connected in the outputs read, so its notification arrives
/// as [`BackendEvent::Changed`] rather than [`BackendEvent::Connected`]. A consumer that
/// queries after subscribing sees the new state either way.
pub(crate) fn start(backend: X11Backend) -> Result<EventReceiver, BackendError> {
    let conn = &backend.connection;
    let edid_atom = conn
        .intern_atom(false, b"EDID")
        .map_err(lost)?
        .reply()
        .map_err(|error| setup_failed("cannot intern the EDID atom", error))?
        .atom;
    conn.randr_select_input(backend.root, notify_mask())
        .map_err(lost)?
        .check()
        .map_err(|error| setup_failed("cannot select RandR notifications", error))?;

    let mut source = X11Source {
        backend,
        hung_up: false,
    };
    let mut outputs = source.read_outputs();
    for _ in 1..ATTEMPTS {
        match outputs {
            Err(BackendError::Request(_)) => outputs = source.read_outputs(),
            _ => break,
        }
    }
    spawn(source, outputs?, edid_atom, REREAD)
}

fn setup_failed(what: &str, error: x11rb::errors::ReplyError) -> BackendError {
    match error {
        x11rb::errors::ReplyError::ConnectionError(error) => lost(error),
        x11rb::errors::ReplyError::X11Error(error) => {
            BackendError::Request(format!("{what}: X11 error {:?}", error.error_kind))
        }
    }
}

/// Runs `source` on a new thread; the returned receiver stops it when dropped.
fn spawn(
    source: impl Source,
    outputs: Outputs,
    edid_atom: u32,
    backoff: Backoff,
) -> Result<EventReceiver, BackendError> {
    let (sender, receiver) = mpsc::channel();
    let (waker, wake) = UnixStream::pair().map_err(|error| {
        BackendError::Request(format!("cannot make the event thread's wake-up: {error}"))
    })?;
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = StopOnDrop {
        stopped: Arc::clone(&stopped),
        waker,
    };
    thread::Builder::new()
        .name("crabrandr-x11-events".into())
        .spawn(move || {
            let stop = Stop { stopped, wake };
            if let Err(error) = run(source, outputs, edid_atom, backoff, &sender, &stop) {
                let _ = sender.send(Err(error));
            }
        })
        .map_err(|error| {
            BackendError::Request(format!("cannot start the event thread: {error}"))
        })?;
    Ok(EventReceiver::new(receiver, stop))
}

/// Tells the thread to stop once the receiver is gone, and wakes it.
struct StopOnDrop {
    stopped: Arc<AtomicBool>,
    waker: UnixStream,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        // Before the wake-up, so that the thread it wakes sees it.
        self.stopped.store(true, Ordering::SeqCst);
        // Closing the socket is not enough: a child being started on another thread has a
        // copy of it until its exec. Fails only when the thread has ended already.
        let _ = self.waker.write_all(&[0]);
    }
}

/// The thread's side of [`StopOnDrop`].
struct Stop {
    stopped: Arc<AtomicBool>,
    /// Can be read once `stopped` is set, and from then on.
    wake: UnixStream,
}

/// Delivers events until the receiver is dropped (`Ok`), or until the connection is lost
/// or re-reads keep failing (`Err`). Returning drops `source`, which closes the connection.
fn run(
    mut source: impl Source,
    mut outputs: Outputs,
    edid_atom: u32,
    backoff: Backoff,
    sender: &Sender<Result<BackendEvent, BackendError>>,
    stop: &Stop,
) -> Result<(), BackendError> {
    let mut reread: Option<Pending> = None;
    while !stop.stopped.load(Ordering::SeqCst) {
        if let Some(event) = source.next_event()? {
            let translation = events::translate(&mut outputs, edid_atom, &event);
            if translation.reread && reread.is_none() {
                reread = Some(Pending::now());
            }
            if !send(sender, translation.events) {
                return Ok(());
            }
            continue;
        }
        if let Some(pending) = &mut reread
            && pending.due <= Instant::now()
        {
            match source.read_outputs() {
                Ok(new) => {
                    reread = None;
                    let changes = events::diff(&outputs, &new);
                    outputs = new;
                    if !send(sender, changes) {
                        return Ok(());
                    }
                    // Events may have come in while the outputs were read.
                    continue;
                }
                Err(BackendError::Request(reason)) => {
                    pending.failed(backoff, reason)?;
                    // Here too: they are in the connection's buffer, so waiting on the
                    // connection would not report them.
                    continue;
                }
                Err(lost) => return Err(lost),
            }
        }
        let timeout = reread
            .as_ref()
            .map(|pending| pending.due.saturating_duration_since(Instant::now()));
        source.wait(&stop.wake, timeout)?;
    }
    Ok(())
}

/// A re-read the thread still has to do.
struct Pending {
    /// When to try.
    due: Instant,
    /// How many tries failed so far.
    failures: u32,
}

impl Pending {
    fn now() -> Self {
        Self {
            due: Instant::now(),
            failures: 0,
        }
    }

    /// Schedules the next try after a failed one, or gives up with `reason` once
    /// `backoff.attempts` tries have failed.
    fn failed(&mut self, backoff: Backoff, reason: String) -> Result<(), BackendError> {
        self.failures += 1;
        if self.failures >= backoff.attempts {
            return Err(BackendError::Request(format!(
                "cannot read the outputs again after {} attempts: {reason}",
                self.failures
            )));
        }
        self.due = Instant::now() + backoff.first * 2u32.pow(self.failures - 1);
        Ok(())
    }
}

/// Sends `events` in order; `false` once the receiver is gone.
fn send(sender: &Sender<Result<BackendEvent, BackendError>>, events: Vec<BackendEvent>) -> bool {
    events
        .into_iter()
        .all(|event| sender.send(Ok(event)).is_ok())
}

/// The X server, through the subscription's own connection.
struct X11Source {
    backend: X11Backend,
    /// The last wait saw the connection hang up or fail.
    hung_up: bool,
}

impl Source for X11Source {
    fn next_event(&mut self) -> Result<Option<Event>, BackendError> {
        match self.backend.connection.poll_for_event().map_err(lost)? {
            Some(event) => Ok(Some(event)),
            None if self.hung_up => Err(BackendError::ConnectionLost(
                "the X server closed the connection".into(),
            )),
            None => Ok(None),
        }
    }

    fn wait(&mut self, wake: &UnixStream, timeout: Option<Duration>) -> Result<(), BackendError> {
        let stream = self.backend.connection.stream();
        let mut fds = [
            PollFd::new(stream, PollFlags::IN),
            PollFd::new(wake, PollFlags::IN),
        ];
        let timeout = timeout
            .map(|timeout| Timespec::try_from(timeout).expect("a retry's delay fits a timespec"));
        match rustix::event::poll(&mut fds, timeout.as_ref()) {
            Ok(_) => {
                self.hung_up = fds[0]
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL);
                Ok(())
            }
            Err(rustix::io::Errno::INTR) => Ok(()),
            Err(error) => Err(BackendError::ConnectionLost(format!(
                "cannot wait on the X connection: {error}"
            ))),
        }
    }

    fn read_outputs(&mut self) -> Result<Outputs, BackendError> {
        match self.backend.read_state()? {
            Read::Done(state, _) => Ok(events::known_outputs(&state)),
            Read::Changed(reason) => Err(BackendError::Request(format!(
                "the configuration changed while the outputs were read: {reason}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::mpsc::{RecvTimeoutError, TryRecvError};

    use crabrandr_core::model::{Connection, ConnectorName};
    use x11rb::protocol::render;

    use super::*;
    use crate::events::KnownOutput;

    const RECV_TIMEOUT: Duration = Duration::from_secs(5);

    /// Retries fast enough for tests.
    const FAST: Backoff = Backoff {
        first: Duration::from_millis(1),
        attempts: 3,
    };

    /// What a scripted source does at each call.
    enum Step {
        Event(Event),
        /// A re-read: the outputs, or the reason of a failed request.
        Reread(Result<Outputs, &'static str>),
        Lose(&'static str),
    }

    /// Plays `steps`; once they run out it only waits. Sets `closed` when dropped and
    /// records when it re-read.
    struct Scripted {
        steps: VecDeque<Step>,
        closed: Arc<AtomicBool>,
        rereads: Arc<Mutex<Vec<Instant>>>,
        waits: Waits,
    }

    /// The timeouts of the waits so far.
    type Waits = Arc<Mutex<Vec<Option<Duration>>>>;

    impl Source for Scripted {
        fn next_event(&mut self) -> Result<Option<Event>, BackendError> {
            match self.steps.front() {
                Some(Step::Event(_)) => match self.steps.pop_front() {
                    Some(Step::Event(event)) => Ok(Some(event)),
                    _ => unreachable!(),
                },
                Some(Step::Lose(reason)) => Err(BackendError::ConnectionLost((*reason).into())),
                _ => Ok(None),
            }
        }

        fn wait(
            &mut self,
            wake: &UnixStream,
            timeout: Option<Duration>,
        ) -> Result<(), BackendError> {
            self.waits.lock().unwrap().push(timeout);
            let timeout = timeout.map(|timeout| Timespec::try_from(timeout).unwrap());
            let mut fds = [PollFd::new(wake, PollFlags::IN)];
            rustix::event::poll(&mut fds, timeout.as_ref()).unwrap();
            Ok(())
        }

        fn read_outputs(&mut self) -> Result<Outputs, BackendError> {
            self.rereads.lock().unwrap().push(Instant::now());
            match self.steps.pop_front() {
                Some(Step::Reread(outputs)) => {
                    outputs.map_err(|reason| BackendError::Request(reason.into()))
                }
                _ => panic!("read the outputs out of script"),
            }
        }
    }

    impl Drop for Scripted {
        fn drop(&mut self) {
            self.closed.store(true, Ordering::Relaxed);
        }
    }

    fn start(steps: Vec<Step>) -> (EventReceiver, Arc<AtomicBool>) {
        let (events, closed, _) = start_with(steps, FAST);
        (events, closed)
    }

    fn start_with(
        steps: Vec<Step>,
        backoff: Backoff,
    ) -> (EventReceiver, Arc<AtomicBool>, Arc<Mutex<Vec<Instant>>>) {
        let (source, closed, rereads, _) = scripted(steps);
        let events = spawn(source, docked(), 300, backoff).unwrap();
        (events, closed, rereads)
    }

    #[allow(clippy::type_complexity)]
    fn scripted(steps: Vec<Step>) -> (Scripted, Arc<AtomicBool>, Arc<Mutex<Vec<Instant>>>, Waits) {
        let closed = Arc::new(AtomicBool::new(false));
        let (rereads, waits) = (Arc::default(), Waits::default());
        let source = Scripted {
            steps: steps.into(),
            closed: Arc::clone(&closed),
            rereads: Arc::clone(&rereads),
            waits: Arc::clone(&waits),
        };
        (source, closed, rereads, waits)
    }

    fn docked() -> Outputs {
        Outputs::from([(
            70,
            KnownOutput {
                name: ConnectorName::new("DP-1"),
                connection: Connection::Disconnected,
                crtc: 0,
            },
        )])
    }

    fn plug(output: u32) -> Event {
        Event::RandrNotify(randr::NotifyEvent {
            response_type: 89,
            sub_code: randr::Notify::OUTPUT_CHANGE,
            sequence: 1,
            u: randr::OutputChange {
                timestamp: 0,
                config_timestamp: 0,
                window: 1,
                output,
                crtc: 0,
                mode: 0,
                rotation: randr::Rotation::ROTATE0,
                connection: randr::Connection::CONNECTED,
                subpixel_order: render::SubPixel::UNKNOWN,
            }
            .into(),
        })
    }

    fn recv(events: &EventReceiver) -> Result<BackendEvent, BackendError> {
        events.recv_timeout(RECV_TIMEOUT).expect("an item in time")
    }

    fn wait_until(flag: &AtomicBool) {
        let deadline = Instant::now() + RECV_TIMEOUT;
        while !flag.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn events_arrive_through_the_receiver() {
        let (events, _) = start(vec![Step::Event(plug(70))]);
        assert_eq!(
            recv(&events),
            Ok(BackendEvent::Connected(ConnectorName::new("DP-1")))
        );
    }

    #[test]
    fn a_lost_connection_is_an_error_item_then_the_channel_closes() {
        let (events, closed) = start(vec![Step::Event(plug(70)), Step::Lose("broken pipe")]);
        assert!(recv(&events).is_ok());
        assert_eq!(
            recv(&events),
            Err(BackendError::ConnectionLost("broken pipe".into()))
        );
        assert_eq!(
            events.recv_timeout(RECV_TIMEOUT),
            Err(RecvTimeoutError::Disconnected)
        );
        assert!(closed.load(Ordering::Relaxed), "connection closed");
    }

    #[test]
    fn dropping_the_receiver_stops_an_idle_thread_and_closes_the_connection() {
        let (events, closed) = start(vec![]);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        let dropped = Instant::now();
        drop(events);
        wait_until(&closed);
        assert!(
            dropped.elapsed() < Duration::from_millis(500),
            "stopped after {:?}",
            dropped.elapsed()
        );
    }

    /// As a consumer stops it whose receiver another thread blocks on.
    #[test]
    fn dropping_the_guard_alone_closes_the_channel() {
        let (events, closed) = start(vec![]);
        let (receiver, guard) = events.into_parts();
        // Let the event thread go to sleep: awake, it would see the flag by itself.
        thread::sleep(Duration::from_millis(200));
        drop(guard);
        assert_eq!(
            receiver.recv_timeout(RECV_TIMEOUT),
            Err(RecvTimeoutError::Disconnected)
        );
        assert!(closed.load(Ordering::Relaxed), "connection closed");
    }

    /// Only a re-read that is due bounds a wait (R-Q-1).
    #[test]
    fn an_idle_thread_waits_without_a_timeout() {
        let (source, _, _, waits) = scripted(vec![
            Step::Event(plug(71)),
            Step::Reread(Err("bad output")),
            Step::Reread(Ok(docked())),
            Step::Event(plug(70)),
        ]);
        let events = spawn(source, docked(), 300, FAST).unwrap();
        // The event after the re-reads has arrived, and nothing is due any more.
        assert!(recv(&events).is_ok());
        let deadline = Instant::now() + RECV_TIMEOUT;
        while waits.lock().unwrap().last() != Some(&None) {
            assert!(Instant::now() < deadline, "no wait without a timeout");
            thread::sleep(Duration::from_millis(5));
        }
        let waited = waits.lock().unwrap().len();
        assert!(
            waits.lock().unwrap()[..waited - 1]
                .iter()
                .all(|wait| wait.is_some_and(|wait| wait <= FAST.first)),
            "the re-read bounds the waits before it"
        );
        thread::sleep(Duration::from_millis(300));
        assert_eq!(waits.lock().unwrap().len(), waited, "it woke while idle");
    }

    #[test]
    fn a_reread_reports_the_difference() {
        let mut after = docked();
        after.insert(
            71,
            KnownOutput {
                name: ConnectorName::new("DP-1-1"),
                connection: Connection::Connected,
                crtc: 0,
            },
        );
        // Output 71 is unknown: its change asks for a reread, which fails once and then
        // finds the new output; a second change of it is then known.
        let (events, _) = start(vec![
            Step::Event(plug(71)),
            Step::Reread(Err("output 71 vanished")),
            Step::Reread(Ok(after)),
            Step::Event(plug(71)),
        ]);
        assert_eq!(
            recv(&events),
            Ok(BackendEvent::Connected(ConnectorName::new("DP-1-1")))
        );
        assert_eq!(
            recv(&events),
            Ok(BackendEvent::Changed(ConnectorName::new("DP-1-1")))
        );
    }

    #[test]
    fn rereads_that_keep_failing_end_with_an_error_item() {
        let (events, closed) = start(vec![
            Step::Event(plug(71)),
            Step::Reread(Err("bad output")),
            Step::Reread(Err("bad output")),
            Step::Reread(Err("still bad")),
        ]);
        assert_eq!(
            recv(&events),
            Err(BackendError::Request(
                "cannot read the outputs again after 3 attempts: still bad".into()
            ))
        );
        assert_eq!(
            events.recv_timeout(RECV_TIMEOUT),
            Err(RecvTimeoutError::Disconnected)
        );
        assert!(closed.load(Ordering::Relaxed), "connection closed");
    }

    #[test]
    fn failed_rereads_are_retried_with_a_doubling_delay() {
        let backoff = Backoff {
            first: Duration::from_millis(20),
            attempts: 4,
        };
        let (events, _, rereads) = start_with(
            vec![
                Step::Event(plug(71)),
                Step::Reread(Err("bad output")),
                Step::Reread(Err("bad output")),
                Step::Reread(Err("bad output")),
                Step::Reread(Err("bad output")),
            ],
            backoff,
        );
        assert!(matches!(recv(&events), Err(BackendError::Request(_))));
        let rereads = rereads.lock().unwrap();
        assert_eq!(rereads.len(), 4);
        for (index, pair) in rereads.windows(2).enumerate() {
            let gap = pair[1] - pair[0];
            assert!(
                gap >= backoff.first * 2u32.pow(index as u32),
                "gap {index}: {gap:?}"
            );
        }
    }
}
