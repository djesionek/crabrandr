//! How the window learns that a daemon started or stopped while it is open. Nothing is
//! asked on a timer (R-Q-1): a thread of its own asks once where an apply would go, and
//! again only when that may have changed:
//!
//! - While a daemon runs the thread keeps its connection to it, on which nothing is sent.
//!   The daemon closes it when it stops.
//! - The directory of the socket is watched (inotify), so a daemon that starts is seen as it
//!   makes its socket.
//!
//! Only an answer that differs from the one before is reported. Nothing is redrawn while
//! nothing changes, and every apply still looks for itself ([`crate::session`]).
//!
//! Two waits have a limit, [`RETRY`]: when it cannot be told whether a daemon runs (it does
//! not answer, or the directory cannot be watched), as nothing announces that this is over;
//! and after a daemon closed the connection, for its socket to go.
//!
//! A daemon that hangs after it has answered keeps its connection open, so it is still shown
//! as running: only asking it again and again would tell. An apply finds out.

use std::{
    ffi::OsStr,
    io::Write as _,
    mem::MaybeUninit,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{ffi::OsStrExt, net::UnixStream},
    },
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use crabrandr::client::Client;
use iced::{
    Subscription,
    futures::{Stream, channel::mpsc as stream},
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::inotify,
};

use crate::{
    follow::Source,
    held::Held,
    session::{Mode, Session},
};

/// How soon the daemon is looked for again where nothing would announce a change.
pub const RETRY: Duration = Duration::from_secs(2);

/// What is found: where applies go, or why that cannot be told.
pub type Found = Result<Mode, String>;

/// [`states`] as the window subscribes to it.
pub fn subscription(source: &Source) -> Subscription<Found> {
    // The function tells it apart from the subscription of [`crate::follow`].
    Subscription::run_with(source.clone(), |source| {
        states(Arc::clone(&source.0), RETRY)
    })
}

/// What is found each time it differs from the time before, the first time too, until the
/// stream is dropped.
pub(crate) fn states(
    session: Arc<Session>,
    retry: Duration,
) -> impl Stream<Item = Found> + Send + 'static {
    let (out, found) = stream::unbounded();
    let spawned = UnixStream::pair().and_then(|(waker, wake)| {
        let out = out.clone();
        thread::Builder::new()
            .name("crabrandr-daemon".into())
            .spawn(move || run(&session, &out, &wake, retry))?;
        Ok(waker)
    });
    let waker = match spawned {
        Ok(waker) => Some(Waker(waker)),
        Err(error) => {
            let _ = out.unbounded_send(Err(format!("cannot start a thread: {error}")));
            None
        }
    };
    Held::new(found, waker)
}

/// Wakes the thread, for good, when the stream is dropped.
struct Waker(UnixStream);

impl Drop for Waker {
    fn drop(&mut self) {
        // Closing the socket is not enough: a child being started on another thread has a
        // copy of it until its exec. Fails only when the thread has ended already.
        let _ = self.0.write_all(&[0]);
    }
}

fn run(
    session: &Session,
    out: &stream::UnboundedSender<Found>,
    wake: &UnixStream,
    retry: Duration,
) {
    let mut last = None;
    loop {
        // Before the question, so that no change after the answer is missed.
        let socket = session.socket.as_deref();
        let watch = socket.and_then(SocketWatch::new);
        let (now, daemon) = match session.daemon() {
            Ok(Some(daemon)) => (Ok(Mode::Daemon), Some(daemon)),
            Ok(None) => (Ok(Mode::Direct), None),
            Err(error) => (Err(format!("{error:#}")), None),
        };
        // Without a place for a socket there is never a daemon.
        let unannounced = now.is_err() || (daemon.is_none() && watch.is_none() && socket.is_some());
        if last.as_ref() != Some(&now) {
            if out.unbounded_send(now.clone()).is_err() {
                return;
            }
            last = Some(now);
        }
        let mut woken = wait(
            wake,
            watch.as_ref(),
            daemon.as_ref(),
            unannounced.then_some(retry),
        );
        if woken == Woken::Closed {
            // It is stopping, and would leave a question unanswered. Its socket goes last.
            woken = wait(wake, watch.as_ref(), None, Some(retry));
        }
        if woken == Woken::WindowGone {
            return;
        }
    }
}

/// Why a [`wait`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Woken {
    WindowGone,
    /// The daemon closed the connection.
    Closed,
    /// Something happened to the socket's file, or the time is up.
    LookAgain,
}

/// Sleeps until one of what it is given has news, or `time` has passed, if there is a limit.
fn wait(
    wake: &UnixStream,
    watch: Option<&SocketWatch>,
    daemon: Option<&Client>,
    time: Option<Duration>,
) -> Woken {
    let until = time.map(|time| Instant::now() + time);
    loop {
        let mut fds = vec![PollFd::new(wake, PollFlags::IN)];
        fds.extend(watch.map(|watch| PollFd::new(&watch.inotify, PollFlags::IN)));
        fds.extend(daemon.map(|daemon| PollFd::from_borrowed_fd(daemon.as_fd(), PollFlags::IN)));
        let left = until.map(|until| until.saturating_duration_since(Instant::now()));
        let timeout = left.map(|left| Timespec::try_from(left).expect("a short time"));
        match poll(&mut fds, timeout.as_ref()) {
            Ok(0) => return Woken::LookAgain,
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => {
                // Not expected; without a wait the thread must not spin.
                eprintln!("crabrandr-gui: cannot wait for the daemon: {error}");
                return Woken::WindowGone;
            }
        }
        let ready: Vec<bool> = fds.iter().map(|fd| !fd.revents().is_empty()).collect();
        if ready[0] {
            return Woken::WindowGone;
        }
        if watch.is_some_and(|watch| ready[1] && watch.concerns_the_socket()) {
            return Woken::LookAgain;
        }
        if daemon.is_some() && ready[ready.len() - 1] {
            return Woken::Closed;
        }
    }
}

/// Watches the directory of the daemon's socket.
struct SocketWatch {
    inotify: OwnedFd,
    /// The socket's file name.
    name: Vec<u8>,
}

impl SocketWatch {
    /// `None` when the directory cannot be watched, as when it is not there.
    fn new(socket: &Path) -> Option<Self> {
        use inotify::{CreateFlags, WatchFlags};
        let (dir, name) = (socket.parent()?, socket.file_name()?);
        let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?;
        inotify::add_watch(
            &inotify,
            dir,
            // The daemon sets the file's mode once it listens, so `ATTRIB` comes when a
            // client can connect; at `CREATE` it may be too early.
            WatchFlags::CREATE
                | WatchFlags::ATTRIB
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF,
        )
        .ok()?;
        Some(Self {
            inotify,
            name: OsStr::as_bytes(name).to_vec(),
        })
    }

    /// Takes in what was reported; whether any of it is about the socket or about the
    /// directory itself, and not about another file in it.
    fn concerns_the_socket(&self) -> bool {
        let mut buffer = [MaybeUninit::uninit(); 4096];
        let mut events = inotify::Reader::new(&self.inotify, &mut buffer);
        let mut concerns = false;
        loop {
            match events.next() {
                Ok(event) => {
                    concerns |= event
                        .file_name()
                        .is_none_or(|name| name.to_bytes() == self.name);
                }
                Err(rustix::io::Errno::INTR) => {}
                // Nothing more is waiting.
                Err(rustix::io::Errno::AGAIN) => return concerns,
                // The watch is of no use any more: look, and make a new one.
                Err(_) => return true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
        sync::mpsc,
    };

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

    /// Answers one client's `hello`; returns its connection, on which it hears nothing more.
    fn serve_one(listener: &UnixListener) -> UnixStream {
        let (mut client, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&client).read_line(&mut line).unwrap();
        assert!(line.contains("hello"), "{line}");
        client
            .write_all(b"{\"id\":1,\"result\":{\"version\":1,\"daemon\":\"test\"}}\n")
            .unwrap();
        client
    }

    /// With a limit far above what the test takes, so that no timer can help.
    const NEVER: Duration = Duration::from_secs(600);

    #[test]
    fn a_running_daemon_is_asked_once_and_its_stop_is_noticed() {
        let h = harness();
        let socket = h.session.socket.clone().unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let mut found = Box::pin(states(Arc::new(h.session), NEVER));
        let client = serve_one(&listener);
        assert_eq!(next(&mut found), Some(Ok(Mode::Daemon)));

        // Another file in the directory is none of its business.
        std::fs::write(socket.with_extension("paused"), "").unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(next(&mut found), None);
        assert!(
            listener.accept().is_err(),
            "asked again though nothing changed"
        );

        // As a daemon stops: its clients first, the socket's file last.
        drop(client);
        assert_eq!(next(&mut found), None, "told before the socket has gone");
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        assert_eq!(next(&mut found), Some(Ok(Mode::Direct)));
    }

    /// The socket's file is there before the daemon listens: a look in between is refused, and
    /// the mode the daemon sets afterwards leads to the next one.
    #[test]
    fn a_daemon_that_listens_a_while_after_its_socket_appeared_is_noticed() {
        use rustix::net;
        let h = harness();
        let path = h.session.socket.clone().unwrap();
        let mut found = Box::pin(states(Arc::new(h.session), NEVER));
        assert_eq!(next(&mut found), Some(Ok(Mode::Direct)));

        let socket = net::socket(net::AddressFamily::UNIX, net::SocketType::STREAM, None).unwrap();
        net::bind(&socket, &net::SocketAddrUnix::new(&path).unwrap()).unwrap();
        assert_eq!(next(&mut found), None, "it cannot be reached yet");
        net::listen(&socket, 8).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let listener = UnixListener::from(socket);
        let serving = thread::spawn(move || serve_one(&listener));
        assert_eq!(next(&mut found), Some(Ok(Mode::Daemon)));
        drop(serving.join().unwrap());
    }

    #[test]
    fn a_killed_daemon_that_leaves_its_socket_is_noticed() {
        let h = harness();
        let listener = UnixListener::bind(h.session.socket.clone().unwrap()).unwrap();
        let mut found = Box::pin(states(Arc::new(h.session), Duration::from_millis(100)));
        let client = serve_one(&listener);
        assert_eq!(next(&mut found), Some(Ok(Mode::Daemon)));
        drop(listener);
        drop(client);
        assert_eq!(next(&mut found), Some(Ok(Mode::Direct)));
    }

    #[test]
    fn a_directory_that_is_not_there_yet_is_looked_for_again() {
        let mut h = harness();
        let dir = h.session.socket.clone().unwrap().with_file_name("later");
        let socket = dir.join("crabrandr.sock");
        h.session.socket = Some(socket.clone());
        let mut found = Box::pin(states(Arc::new(h.session), Duration::from_millis(20)));
        assert_eq!(next(&mut found), Some(Ok(Mode::Direct)));
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&dir)
            .unwrap();
        fake_daemon(&socket, None);
        assert_eq!(next(&mut found), Some(Ok(Mode::Daemon)));
    }

    #[test]
    fn the_thread_ends_with_the_window_while_nothing_happens() {
        for daemon in [false, true] {
            let mut h = harness();
            // Dropped with the session, by the thread as its last owner.
            let (alive, ended) = mpsc::channel::<()>();
            h.session.lid = Box::new(move || {
                let _ = &alive;
                None
            });
            if daemon {
                fake_daemon(h.session.socket.as_deref().unwrap(), None);
            }
            let mut found = Box::pin(states(Arc::new(h.session), NEVER));
            assert!(next(&mut found).is_some());
            drop(found);
            assert_eq!(
                ended.recv_timeout(Duration::from_secs(10)),
                Err(mpsc::RecvTimeoutError::Disconnected),
                "the thread still runs (daemon: {daemon})"
            );
        }
    }
}
