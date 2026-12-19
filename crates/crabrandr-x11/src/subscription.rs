//! The event subscription (R-X11-4): its own X connection, read on its own thread.
//!
//! The thread waits on the connection with a timeout of [`POLL_INTERVAL`], so it notices
//! a dropped [`EventReceiver`] that soon even when no event arrives, and then closes the
//! connection by dropping it. What an event means is decided in [`events`](crate::events);
//! the loop here only moves events and re-reads the outputs when asked to.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use crabrandr_core::backend::{BackendError, BackendEvent, EventReceiver};
use rustix::event::{PollFd, PollFlags, Timespec};
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::ConnectionExt as _;

use crate::backend::{ATTEMPTS, Read, X11Backend, lost};
use crate::events::{self, Outputs};

/// How long the thread waits for an event before it checks whether the receiver is gone.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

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

    /// Waits at most `timeout` for more to read.
    fn wait(&mut self, timeout: Duration) -> Result<(), BackendError>;

    /// Reads every output again. `None` when no consistent read succeeded this time, as when
    /// the configuration keeps changing or an output vanished mid-read; the error is
    /// reserved for a lost connection.
    fn read_outputs(&mut self) -> Result<Option<Outputs>, BackendError>;
}

/// Starts a subscription on `backend`, a connection of its own: selects the RandR
/// notifications, reads the outputs, and hands both to a new thread.
///
/// Notifications are selected before the outputs are read, so a change in between is
/// reported, at worst twice.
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
    let outputs = (0..ATTEMPTS)
        .find_map(|_| source.read_outputs().transpose())
        .unwrap_or_else(|| {
            Err(BackendError::Request(
                "the configuration kept changing while the outputs were read".into(),
            ))
        })?;
    spawn(source, outputs, edid_atom)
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
) -> Result<EventReceiver, BackendError> {
    let (sender, receiver) = mpsc::channel();
    let stop = StopOnDrop(Arc::new(AtomicBool::new(false)));
    let stopped = Arc::clone(&stop.0);
    thread::Builder::new()
        .name("crabrandr-x11-events".into())
        .spawn(move || {
            if let Err(error) = run(source, outputs, edid_atom, &sender, &stopped) {
                let _ = sender.send(Err(error));
            }
        })
        .map_err(|error| {
            BackendError::Request(format!("cannot start the event thread: {error}"))
        })?;
    Ok(EventReceiver::new(receiver, stop))
}

/// Tells the thread to stop once the receiver is gone.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Delivers events until the receiver is dropped (`Ok`) or the connection is lost (`Err`).
/// Returning drops `source`, which closes the connection.
fn run(
    mut source: impl Source,
    mut outputs: Outputs,
    edid_atom: u32,
    sender: &Sender<Result<BackendEvent, BackendError>>,
    stop: &AtomicBool,
) -> Result<(), BackendError> {
    let mut reread = false;
    while !stop.load(Ordering::Relaxed) {
        if let Some(event) = source.next_event()? {
            let translation = events::translate(&mut outputs, edid_atom, &event);
            reread |= translation.reread;
            if !send(sender, translation.events) {
                return Ok(());
            }
            continue;
        }
        // Without a consistent read the configuration is still moving and more events
        // are on their way: `reread` stays set, so the next round reads again.
        if reread && let Some(new) = source.read_outputs()? {
            reread = false;
            let changes = events::diff(&outputs, &new);
            outputs = new;
            if !send(sender, changes) {
                return Ok(());
            }
            // Events may have come in while the outputs were read.
            continue;
        }
        source.wait(POLL_INTERVAL)?;
    }
    Ok(())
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

    fn wait(&mut self, timeout: Duration) -> Result<(), BackendError> {
        let stream = self.backend.connection.stream();
        let mut fds = [PollFd::new(stream, PollFlags::IN)];
        let timeout = Timespec::try_from(timeout).expect("the poll interval fits a timespec");
        match rustix::event::poll(&mut fds, Some(&timeout)) {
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

    fn read_outputs(&mut self) -> Result<Option<Outputs>, BackendError> {
        match self.backend.read_state() {
            Ok(Read::Done(state)) => Ok(Some(events::known_outputs(&state))),
            Ok(Read::Changed(_)) | Err(BackendError::Request(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
    use std::time::Instant;

    use crabrandr_core::model::{Connection, ConnectorName};
    use x11rb::protocol::render;

    use super::*;
    use crate::events::KnownOutput;

    const RECV_TIMEOUT: Duration = Duration::from_secs(5);

    /// What a scripted source does at each call.
    enum Step {
        Event(Event),
        Reread(Option<Outputs>),
        Lose(&'static str),
    }

    /// Plays `steps`; once they run out it only waits. Sets `closed` when dropped.
    struct Scripted {
        steps: VecDeque<Step>,
        closed: Arc<AtomicBool>,
    }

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

        fn wait(&mut self, timeout: Duration) -> Result<(), BackendError> {
            if self.steps.is_empty() {
                thread::sleep(timeout);
            }
            Ok(())
        }

        fn read_outputs(&mut self) -> Result<Option<Outputs>, BackendError> {
            match self.steps.pop_front() {
                Some(Step::Reread(outputs)) => Ok(outputs),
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
        let closed = Arc::new(AtomicBool::new(false));
        let source = Scripted {
            steps: steps.into(),
            closed: Arc::clone(&closed),
        };
        (spawn(source, docked(), 0).unwrap(), closed)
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
            dropped.elapsed() < POLL_INTERVAL * 5,
            "stopped after {:?}",
            dropped.elapsed()
        );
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
            Step::Reread(None),
            Step::Reread(Some(after)),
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
}
