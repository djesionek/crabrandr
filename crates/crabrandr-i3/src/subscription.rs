//! Event subscription on its own connection and thread.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::client::{SUBSCRIBE, SuccessReply, exchange, socket_path};
use crate::error::{Error, Result};
use crate::frame::read_message;
use crate::types::{Event, EventKind};

const BACKOFF_START: Duration = Duration::from_millis(20);
const BACKOFF_MAX: Duration = Duration::from_secs(2);
const STOP_POLL: Duration = Duration::from_millis(10);

type SharedStream = Arc<Mutex<Option<UnixStream>>>;

/// A running subscription. It owns a second connection to i3, separate from any
/// [`Client`](crate::Client), and a thread that feeds [`Subscription::events`].
///
/// When the connection drops (for example because i3 restarts in place) the thread
/// reconnects with backoff, subscribes again and delivers [`Event::Reconnected`] so the
/// consumer knows events may have been missed. Dropping the subscription stops the thread.
#[derive(Debug)]
pub struct Subscription {
    rx: Receiver<Event>,
    stop: Arc<AtomicBool>,
    current: SharedStream,
    handle: Option<JoinHandle<()>>,
}

impl Subscription {
    /// Subscribes using the socket found by [`socket_path`].
    pub fn subscribe(kinds: &[EventKind]) -> Result<Subscription> {
        Subscription::subscribe_at(socket_path()?, kinds)
    }

    /// Subscribes on a specific socket. Fails if i3 cannot be reached now; later
    /// connection losses are retried until the subscription is dropped.
    pub fn subscribe_at(path: impl AsRef<Path>, kinds: &[EventKind]) -> Result<Subscription> {
        let path = path.as_ref().to_path_buf();
        let names: Vec<&str> = kinds.iter().map(|k| k.name()).collect();
        let payload = serde_json::to_vec(&names)?;
        let current: SharedStream = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let first = open(&path, &payload, &current)?;
        let (tx, rx) = mpsc::channel();
        let worker = Worker {
            path,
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

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(stream) = self.current.lock().unwrap().take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Connects, subscribes and publishes the stream in `current` so `Drop` can close it.
fn open(path: &PathBuf, payload: &[u8], current: &SharedStream) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(path)?;
    let reply: SuccessReply = serde_json::from_slice(&exchange(&mut stream, SUBSCRIBE, payload)?)?;
    if !reply.success {
        return Err(Error::Rejected(
            reply.error.unwrap_or_else(|| "subscribe failed".into()),
        ));
    }
    *current.lock().unwrap() = Some(stream.try_clone()?);
    Ok(stream)
}

struct Worker {
    path: PathBuf,
    payload: Vec<u8>,
    current: SharedStream,
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<Event>,
}

impl Worker {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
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
                    // An event this crate cannot parse is skipped, not fatal.
                    if let Ok(event) = Event::parse(kind, &body)
                        && self.tx.send(event).is_err()
                    {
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
            if let Ok(stream) = open(&self.path, &self.payload, &self.current) {
                // Drop may have run between the check and `open` storing the clone.
                if self.stopped() {
                    return None;
                }
                return Some(stream);
            }
            let mut waited = Duration::ZERO;
            while waited < delay {
                if self.stopped() {
                    return None;
                }
                thread::sleep(STOP_POLL);
                waited += STOP_POLL;
            }
            delay = (delay * 2).min(BACKOFF_MAX);
        }
    }
}
