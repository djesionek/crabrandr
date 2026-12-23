//! Event subscription on its own connection and thread.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::client::{
    DEFAULT_TIMEOUT, SUBSCRIBE, SuccessReply, exchange, set_timeouts, socket_path,
};
use crate::error::{Error, Result};
use crate::frame::read_message;
use crate::types::{Event, EventKind};

/// The waits between tries to connect again: nothing announces that i3 is back.
const BACKOFF_START: Duration = Duration::from_millis(20);
const BACKOFF_MAX: Duration = Duration::from_secs(2);

type SharedStream = Arc<Mutex<Option<UnixStream>>>;

/// Whether the thread is to end. Setting it also ends a wait between two tries to connect.
#[derive(Debug, Default)]
struct Stop {
    set: Mutex<bool>,
    changed: Condvar,
}

impl Stop {
    fn set(&self) {
        *self.set.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn is_set(&self) -> bool {
        *self.set.lock().unwrap()
    }

    /// Waits `time`, or until it is set, if that is sooner. Whether it is set.
    fn wait(&self, time: Duration) -> bool {
        let set = self.set.lock().unwrap();
        *self
            .changed
            .wait_timeout_while(set, time, |set| !*set)
            .unwrap()
            .0
    }
}

/// A running subscription. It owns a second connection to i3, separate from any
/// [`Client`](crate::Client), and a thread that feeds [`Subscription::events`].
///
/// When the connection drops (for example because i3 restarts in place) the thread
/// reconnects with backoff, subscribes again and delivers [`Event::Reconnected`] so the
/// consumer knows events may have been missed. Dropping the subscription stops the thread.
#[derive(Debug)]
pub struct Subscription {
    rx: Receiver<Event>,
    stop: Arc<Stop>,
    current: SharedStream,
    handle: Option<JoinHandle<()>>,
}

impl Subscription {
    /// Subscribes using the socket found by [`socket_path`].
    pub fn subscribe(kinds: &[EventKind]) -> Result<Subscription> {
        Subscription::start(Source::Discover, kinds)
    }

    /// Subscribes on a specific socket. Fails if i3 cannot be reached now; later
    /// connection losses are retried until the subscription is dropped.
    pub fn subscribe_at(path: impl AsRef<Path>, kinds: &[EventKind]) -> Result<Subscription> {
        Subscription::start(Source::Fixed(path.as_ref().to_path_buf()), kinds)
    }

    fn start(source: Source, kinds: &[EventKind]) -> Result<Subscription> {
        let names: Vec<&str> = kinds.iter().map(|k| k.name()).collect();
        let payload = serde_json::to_vec(&names)?;
        let current: SharedStream = Arc::default();
        let stop = Arc::<Stop>::default();
        let first = open(&source.path()?, &payload, &current, &stop)?;
        let (tx, rx) = mpsc::channel();
        let worker = Worker {
            source,
            payload,
            current: current.clone(),
            stop: stop.clone(),
            tx,
        };
        let handle = thread::Builder::new()
            .name("crabrandr-i3-events".into())
            .spawn(move || worker.run(first))?;
        Ok(Subscription {
            rx,
            stop,
            current,
            handle: Some(handle),
        })
    }

    /// The channel events arrive on.
    pub fn events(&self) -> &Receiver<Event> {
        &self.rx
    }
}

impl Subscription {
    /// A handle that ends the subscription's thread from another thread without dropping
    /// the subscription: the event channel then reports a disconnect, so a consumer that
    /// blocks on it wakes up instead of polling a flag.
    pub fn stopper(&self) -> Stopper {
        Stopper {
            stop: self.stop.clone(),
            current: self.current.clone(),
        }
    }
}

/// Ends a [`Subscription`]'s thread; see [`Subscription::stopper`].
#[derive(Debug, Clone)]
pub struct Stopper {
    stop: Arc<Stop>,
    current: SharedStream,
}

impl Stopper {
    /// Stops the subscription's thread. It does not wait for it.
    pub fn stop(&self) {
        self.stop.set();
        if let Some(stream) = self.current.lock().unwrap().take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stopper().stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Where the socket path comes from.
enum Source {
    Fixed(PathBuf),
    /// Looked up again on every reconnect: a full i3 restart changes the path.
    Discover,
}

impl Source {
    fn path(&self) -> Result<PathBuf> {
        match self {
            Source::Fixed(p) => Ok(p.clone()),
            Source::Discover => socket_path(),
        }
    }
}

/// Connects and subscribes. The stream is published in `current` before the handshake
/// so `Drop` can close it even while we wait for the reply, which is bounded by a
/// timeout. Afterwards reads block without limit: events come when they come.
fn open(path: &Path, payload: &[u8], current: &SharedStream, stop: &Stop) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(path)?;
    set_timeouts(&stream, Some(DEFAULT_TIMEOUT))?;
    *current.lock().unwrap() = Some(stream.try_clone()?);
    if stop.is_set() {
        return Err(Error::Io(std::io::ErrorKind::Interrupted.into()));
    }
    let reply: SuccessReply = serde_json::from_slice(&exchange(&mut stream, SUBSCRIBE, payload)?)?;
    if !reply.success {
        return Err(Error::Rejected(
            reply.error.unwrap_or_else(|| "subscribe failed".into()),
        ));
    }
    stream.set_write_timeout(Some(DEFAULT_TIMEOUT))?;
    stream.set_read_timeout(None)?;
    Ok(stream)
}

struct Worker {
    source: Source,
    payload: Vec<u8>,
    current: SharedStream,
    stop: Arc<Stop>,
    tx: mpsc::Sender<Event>,
}

impl Worker {
    fn stopped(&self) -> bool {
        self.stop.is_set()
    }

    fn run(self, first: UnixStream) {
        let mut stream = first;
        loop {
            if !self.pump(&mut stream) {
                return;
            }
            match self.reconnect() {
                Some(s) => stream = s,
                None => return,
            }
            if self.tx.send(Event::Reconnected).is_err() {
                return;
            }
        }
    }

    /// Forwards events until the connection fails. Returns false when the thread
    /// should end instead of reconnecting.
    fn pump(&self, stream: &mut UnixStream) -> bool {
        loop {
            match read_message(stream) {
                Ok((kind, body)) if kind & 0x8000_0000 != 0 => {
                    // An unparsable event is not dropped silently: tell the consumer.
                    let event = Event::parse(kind, &body).unwrap_or(Event::Unparsed {
                        kind: kind & 0x7fff_ffff,
                    });
                    if self.tx.send(event).is_err() {
                        return false;
                    }
                }
                Ok(_) => {}
                Err(_) => return !self.stopped(),
            }
        }
    }

    fn reconnect(&self) -> Option<UnixStream> {
        let mut delay = BACKOFF_START;
        loop {
            if self.stopped() {
                return None;
            }
            let opened = self
                .source
                .path()
                .and_then(|p| open(&p, &self.payload, &self.current, &self.stop));
            if let Ok(stream) = opened {
                // Drop may have run between the check and `open` storing the clone.
                if self.stopped() {
                    return None;
                }
                return Some(stream);
            }
            if self.stop.wait(delay) {
                return None;
            }
            delay = (delay * 2).min(BACKOFF_MAX);
        }
    }
}
