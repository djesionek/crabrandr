//! The daemon: a Unix socket server for the protocol in [`crate::protocol`] (R-DMN-6).
//!
//! It owns the socket (mode 0600 in a private directory, one daemon at a time through a lock
//! file, a stale socket is replaced, the file is removed on exit), reads request lines and
//! answers them. Applies requested by clients run through [`Applies`], which owns the
//! engine and the connection to the display (R-DMN-7). The match-and-apply loop
//! ([`MatchLoop`], R-DMN-1) applies through [`Applies::apply_automatic`], which takes its
//! permits from [`PauseState`]. Around those applies the window manager task ([`WmLoop`])
//! keeps and restores workspaces and windows (SPEC §4.4).
//!
//! On shutdown the daemon starts no further apply, waits for the one under way, takes back
//! a trial nobody confirmed, both within [`SHUTDOWN_WAIT`], and only then removes the socket
//! and lets the lock go ([`Stopped`]), so neither a second daemon nor a CLI apply runs
//! recovery beside it. A second signal ends the wait at once.
//!
//! No client can stall the loop: every connection has its own task and a bounded queue of
//! outgoing lines, and a connection whose queue is full is disconnected.
//!
//! It runs on one tokio current-thread runtime (IMPLEMENTATION §1). [`Server::bind`] is
//! separate from [`Server::serve`]: once `bind` returns, clients can connect, so tests need
//! no sleeping to wait for the daemon.

use std::{
    fmt,
    fs::{self, File, OpenOptions, Permissions},
    future::Future,
    io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::UnixListener as StdUnixListener,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    runtime::Runtime,
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc},
    task::{JoinHandle, JoinSet},
};

mod applies;
mod forward;
mod lid;
mod link;
mod matching;
mod notify;
mod pause;
mod wm;

pub use applies::{
    Again, Applies, AutoApplied, AutoApplyError, Automatic, Connect, DisplayConfig, REVERT_RETRY,
    ReadLid,
};
pub use lid::{LidChanges, LidNudge, lid_reader, watch_lid};
pub use matching::{MatchConfig, MatchLoop, RETRY_FIRST, RETRY_MAX, RETRY_WAITS};
pub use notify::Notices;
pub use pause::{ApplyPermit, LookEnd, PauseError, PauseState, Resumed};
pub use wm::{ConnectWm, Wm, WmConfig, WmLoop};

use crate::{
    paths::{self, RuntimeDirError},
    protocol::{
        Call, DRAIN_TIMEOUT, ErrorCode, Event, HelloResult, IDLE_TIMEOUT, MAX_CONNECTIONS,
        MAX_LINE_BYTES, OUTBOUND_QUEUE, PAUSE_WAIT, Response, StatusResult, SupportedVersions,
        parse_request,
    },
};

/// How long the accept loop waits after a failed `accept` (typically out of file
/// descriptors) before it tries again.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// How long a stopping daemon waits for the apply under way and the revert of a running
/// trial together (R-DMN-8). Below systemd's default stop timeout of 90 s.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(30);

/// Exit status of `crabrandr daemon` when another daemon already holds the socket. Service
/// managers must not treat it as a crash: the unit lists it in `RestartPreventExitStatus=`.
pub const EXIT_ALREADY_RUNNING: u8 = 3;

/// Exit status of `crabrandr daemon` when `config.toml` cannot be read or is invalid. A
/// restart cannot fix that, so the unit lists it in `RestartPreventExitStatus=` too.
pub const EXIT_BAD_CONFIG: u8 = 4;

/// Why the daemon could not take its socket.
#[derive(Debug)]
pub enum StartError {
    /// Another daemon holds the lock next to the socket.
    AlreadyRunning(PathBuf),
    /// The directory of the socket is not private to the user.
    RuntimeDir(RuntimeDirError),
    /// The path exists and is not a socket; it is left alone.
    NotASocket(PathBuf),
    /// The configuration file cannot be read or is invalid.
    Config {
        path: PathBuf,
        source: crabrandr_core::config::ConfigError,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning(path) => {
                write!(f, "another daemon is already running on {}", path.display())
            }
            Self::RuntimeDir(error) => error.fmt(f),
            Self::NotASocket(path) => write!(
                f,
                "{} exists and is not a socket; remove it to start the daemon",
                path.display()
            ),
            // The cause is the error's source; `{:#}` appends it.
            Self::Io { path, .. } => write!(f, "cannot use {}", path.display()),
            Self::Config { path, .. } => write!(f, "cannot load {}", path.display()),
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Config { source, .. } => Some(source),
            Self::RuntimeDir(error) => error.source(),
            _ => None,
        }
    }
}

/// The socket file this daemon created. It is removed on drop, but only while the path
/// still holds that very file: a socket another daemon put there later is not ours.
struct SocketFile {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        match fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.dev() == self.dev && meta.ino() == self.ino => {
                if let Err(error) = fs::remove_file(&self.path) {
                    tracing::warn!(path = %self.path.display(), %error, "cannot remove the socket");
                }
            }
            Ok(_) => tracing::warn!(
                path = %self.path.display(),
                "the socket was replaced; leaving it alone"
            ),
            Err(_) => {}
        }
    }
}

/// Where subscribers hear about events. Cloneable; the daemon's loops publish through it.
#[derive(Clone, Default)]
pub struct Events(Arc<Mutex<Subscribers>>);

#[derive(Default)]
struct Subscribers {
    next_id: u64,
    list: Vec<Subscriber>,
}

struct Subscriber {
    id: u64,
    queue: mpsc::Sender<Arc<[u8]>>,
    /// Wakes the connection so it closes.
    kick: Arc<Notify>,
    /// One of the daemon's own loops, not a client: named in the log when it falls behind.
    internal: Option<&'static str>,
}

impl Events {
    /// Queues `event` for every subscriber without waiting. A subscriber whose queue is full
    /// has fallen behind: it is dropped and its connection closed; it reconnects and calls
    /// `status`.
    pub fn publish(&self, event: &Event) {
        let mut line = match serde_json::to_vec(event) {
            Ok(line) => line,
            Err(error) => {
                tracing::error!(%error, "cannot serialise an event");
                return;
            }
        };
        line.push(b'\n');
        let line: Arc<[u8]> = line.into();
        let mut subscribers = self.0.lock().unwrap();
        subscribers
            .list
            .retain(|subscriber| match subscriber.queue.try_send(line.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    match subscriber.internal {
                        Some(listener) => tracing::debug!(
                            listener,
                            "the daemon's own listener fell behind on its events; it listens again"
                        ),
                        None => tracing::warn!("a subscriber fell behind; disconnecting it"),
                    }
                    subscriber.kick.notify_one();
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
    }

    fn subscribe(&self, queue: mpsc::Sender<Arc<[u8]>>, kick: Arc<Notify>) -> u64 {
        self.add(queue, kick, None)
    }

    /// Subscribes one of the daemon's own loops, `name`. When it falls behind it is dropped
    /// and kicked like a client, but the log says so quietly: it subscribes again.
    fn subscribe_internal(
        &self,
        name: &'static str,
        queue: mpsc::Sender<Arc<[u8]>>,
        kick: Arc<Notify>,
    ) -> u64 {
        self.add(queue, kick, Some(name))
    }

    fn add(
        &self,
        queue: mpsc::Sender<Arc<[u8]>>,
        kick: Arc<Notify>,
        internal: Option<&'static str>,
    ) -> u64 {
        let mut subscribers = self.0.lock().unwrap();
        subscribers.next_id += 1;
        let id = subscribers.next_id;
        subscribers.list.push(Subscriber {
            id,
            queue,
            kick,
            internal,
        });
        id
    }

    fn unsubscribe(&self, id: u64) {
        self.0.lock().unwrap().list.retain(|s| s.id != id);
    }

    /// Number of subscribers, for tests.
    #[cfg(test)]
    pub(crate) fn subscribers(&self) -> usize {
        self.0.lock().unwrap().list.len()
    }
}

/// A bound, listening socket.
pub struct Server {
    listener: UnixListener,
    events: Events,
    pause: PauseState,
    /// `None` until [`Server::attach_display`]; requests to apply fail until then.
    applies: Option<Applies>,
    /// The clients being served, and the places left for more.
    connections: JoinSet<()>,
    limit: Arc<Semaphore>,
    file: SocketFile,
    lock: Lock,
    /// [`SHUTDOWN_WAIT`], shorter in tests.
    shutdown_wait: Duration,
    /// Notified by a second signal: abandon the apply under way at once.
    abandon: Arc<Notify>,
}

/// What a daemon that stopped serving still holds: its socket and its lock. Keep it until
/// the runtime has shut down ([`Stopped::shut_down`]).
///
/// Dropping it closes the socket, removes its file and lets the lock go, unless an apply
/// was abandoned: then all three stay as they are until the process ends, as that apply's
/// thread runs until then. The kernel releases the lock at exit; the next daemon replaces
/// the socket file and takes the apply back from its record (SPEC §7 case 11).
#[must_use]
pub struct Stopped {
    held: Option<Held>,
    abandoned: bool,
}

/// Field order is drop order: the socket closes, its file goes, then the lock is let go.
struct Held {
    _listener: StdUnixListener,
    _file: SocketFile,
    _lock: Lock,
}

impl Stopped {
    /// Shuts `runtime` down, without waiting for an abandoned apply, then lets go.
    pub fn shut_down(self, runtime: Runtime) {
        if self.abandoned {
            runtime.shutdown_background();
        } else {
            drop(runtime);
        }
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        if self.abandoned {
            std::mem::forget(self.held.take());
        }
    }
}

/// The lock that makes this the only daemon on its socket, held until it is dropped.
#[derive(Debug)]
struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the file is not enough: a child being started on another thread has a copy
        // of the descriptor until its exec, and the lock lasts as long as any copy.
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "cannot release the daemon's lock");
        }
    }
}

/// Takes the lock that makes this the only daemon on `socket`.
fn take_lock(socket: &Path) -> Result<Lock, StartError> {
    let path = socket.with_extension("lock");
    let io_error = |source| StartError::Io {
        path: path.clone(),
        source,
    };
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(io_error)?;
    match file.try_lock() {
        Ok(()) => Ok(Lock(file)),
        Err(fs::TryLockError::WouldBlock) => Err(StartError::AlreadyRunning(socket.to_owned())),
        Err(fs::TryLockError::Error(error)) => Err(io_error(error)),
    }
}

impl Server {
    /// Takes the socket at `path`. The directory must be private to the user. The lock file
    /// next to the socket is taken first, for the daemon's whole life; whoever holds it is
    /// the only daemon, so a socket found afterwards is stale and is replaced. Sets mode
    /// 0600. Must run inside the tokio runtime.
    pub fn bind(path: &Path) -> Result<Self, StartError> {
        let io_error = |source| StartError::Io {
            path: path.to_owned(),
            source,
        };
        paths::check_socket_dir(path).map_err(StartError::RuntimeDir)?;
        let lock = take_lock(path)?;
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_socket() => {
                tracing::info!(path = %path.display(), "removing a stale socket");
                fs::remove_file(path).map_err(io_error)?;
            }
            Ok(_) => return Err(StartError::NotASocket(path.to_owned())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
        let std_listener = StdUnixListener::bind(path).map_err(io_error)?;
        let meta = fs::symlink_metadata(path).map_err(io_error)?;
        // From here on the file is ours and goes away with `file`.
        let file = SocketFile {
            path: path.to_owned(),
            dev: meta.dev(),
            ino: meta.ino(),
        };
        fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(io_error)?;
        std_listener.set_nonblocking(true).map_err(io_error)?;
        let listener = UnixListener::from_std(std_listener).map_err(io_error)?;
        tracing::info!(path = %path.display(), "listening");
        let events = Events::default();
        let pause = PauseState::new(events.clone(), Some(path.with_extension("paused")));
        Ok(Self {
            listener,
            events,
            pause,
            applies: None,
            connections: JoinSet::new(),
            limit: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            file,
            lock,
            shutdown_wait: SHUTDOWN_WAIT,
            abandon: Arc::default(),
        })
    }

    /// The event hub of this server.
    pub fn events(&self) -> Events {
        self.events.clone()
    }

    /// The pause state of this server; the match-and-apply loop takes its permits from it.
    pub fn pause_state(&self) -> PauseState {
        self.pause.clone()
    }

    /// Gives the server its engine and display: connects and runs the recovery (a trial or
    /// an apply cut short by a crash is taken back, SPEC §7 case 11) before any client is
    /// served. Taking the socket first makes sure only one daemon does this.
    ///
    /// The recovery waits for the apply lock: an editor without the daemon holds it for as
    /// long as its trial runs. Once that has lasted a while, clients are accepted and told
    /// so in answer to whatever they ask, until the lock is taken.
    pub async fn attach_display(&mut self, config: DisplayConfig) -> Applies {
        let applies = Applies::new(config, self.events.clone(), self.pause.clone());
        // Kept before it connects: a shutdown during the recovery waits for it too.
        self.applies = Some(applies.clone());
        {
            let mut held_up = applies.held_up();
            let connecting = applies.reconnect();
            tokio::pin!(connecting);
            loop {
                let refusing = *held_up.borrow_and_update();
                tokio::select! {
                    _ = &mut connecting => break,
                    accepted = self.listener.accept(), if refusing => match accepted {
                        Ok((stream, _)) => self.admit(stream),
                        Err(error) => {
                            tracing::warn!(%error, "accept failed; backing off");
                            tokio::time::sleep(ACCEPT_BACKOFF).await;
                        }
                    },
                    Ok(()) = held_up.changed() => {}
                    Some(_) = self.connections.join_next(), if !self.connections.is_empty() => {}
                }
            }
        }
        applies
    }

    /// Serves `stream` in a task of its own, or refuses it over the limit.
    fn admit(&mut self, stream: UnixStream) {
        let Ok(permit) = self.limit.clone().try_acquire_owned() else {
            refuse(&stream);
            return;
        };
        let shared = Shared {
            events: self.events.clone(),
            pause: self.pause.clone(),
            applies: self.applies.clone(),
        };
        self.connections
            .spawn(connection(stream, shared, IDLE_TIMEOUT, permit));
    }

    #[cfg(test)]
    pub(crate) fn set_shutdown_wait(&mut self, wait: Duration) {
        self.shutdown_wait = wait;
    }

    /// What to notify to abandon the apply a stopping daemon is waiting for.
    #[cfg(test)]
    pub(crate) fn abandon_handle(&self) -> Arc<Notify> {
        self.abandon.clone()
    }

    /// Serves clients until `shutdown` completes, then drops the connections and stops
    /// ([`Server::stop`]). At most [`MAX_CONNECTIONS`] clients are served at once; one more
    /// gets a `too_many_connections` error and is closed. A failing `accept` is logged and
    /// retried after a pause.
    pub async fn serve(mut self, shutdown: impl Future<Output = ()>) -> io::Result<Stopped> {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => self.admit(stream),
                    Err(error) if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted
                    ) => {}
                    Err(error) => {
                        tracing::warn!(%error, "accept failed; backing off");
                        tokio::select! {
                            () = &mut shutdown => break,
                            () = tokio::time::sleep(ACCEPT_BACKOFF) => {}
                        }
                    }
                },
                Some(_) = self.connections.join_next(), if !self.connections.is_empty() => {}
            }
        }
        self.stop().await
    }

    /// Stops without serving: no further apply starts, the one under way finishes and an
    /// unconfirmed trial is taken back ([`Applies::stop`]), within [`SHUTDOWN_WAIT`], less
    /// when told to abandon it. The socket and the lock go to the [`Stopped`] returned.
    async fn stop(mut self) -> io::Result<Stopped> {
        tracing::info!("shutting down");
        // Waits until every connection is gone, its subscription and writer with it.
        self.connections.shutdown().await;
        let finished = match &self.applies {
            Some(applies) => tokio::select! {
                // With the engine free and no trial there is nothing to abandon, whatever
                // was signalled.
                biased;
                finished = applies.stop(self.shutdown_wait) => finished,
                () = self.abandon.notified() => false,
            },
            None => true,
        };
        if !finished {
            if self.applies.as_ref().is_some_and(Applies::revert_running) {
                tracing::warn!(
                    "the revert of the trial has not finished; abandoning it. The next start \
                     takes the trial back from its record"
                );
            } else {
                tracing::warn!(
                    "an apply has not finished; abandoning it. The next start takes it back \
                     from its record, if it wrote one"
                );
            }
        }
        Ok(Stopped {
            held: Some(Held {
                _listener: self.listener.into_std()?,
                _file: self.file,
                _lock: self.lock,
            }),
            abandoned: !finished,
        })
    }
}

/// Runs a bound `server` until `shutdown` completes: attaches `display`, starts the
/// match-and-apply loop, calls `ready` and serves. A shutdown that comes while the first
/// connection and recovery run stops the daemon as one while serving does.
pub(crate) async fn run_server(
    mut server: Server,
    display: Option<DisplayConfig>,
    matching: Option<MatchConfig>,
    shutdown: impl Future<Output = ()>,
    ready: impl FnOnce(&Server),
) -> io::Result<Stopped> {
    tokio::pin!(shutdown);
    if let Some(display) = display {
        let attached = tokio::select! {
            biased;
            () = &mut shutdown => None,
            applies = server.attach_display(display) => Some(applies),
        };
        let Some(applies) = attached else {
            return server.stop().await;
        };
        if let Some(matching) = matching {
            // Stops with the runtime.
            tokio::spawn(MatchLoop::new(applies, server.events(), matching).run());
        }
    }
    ready(&server);
    server.serve(shutdown).await
}

/// Tells a client over the limit so, without waiting for it: a fresh socket has room for
/// one short line.
fn refuse(stream: &UnixStream) {
    tracing::warn!("too many connections; refusing one");
    let response = Response::error(
        None,
        ErrorCode::TooManyConnections,
        format!("the daemon serves at most {MAX_CONNECTIONS} clients at once"),
    );
    if let Ok(mut line) = serde_json::to_vec(&response) {
        line.push(b'\n');
        let _ = stream.try_write(&line);
    }
}

/// What a client is told while the daemon waits for the apply lock.
const HELD_UP: &str = "the daemon is starting and waits until another crabrandr process (an \
                       editor's trial without the daemon, say) has ended; nothing was done, \
                       try again then";

/// What every connection shares with the rest of the daemon.
#[derive(Clone)]
struct Shared {
    events: Events,
    pause: PauseState,
    applies: Option<Applies>,
}

/// What one connection has done so far.
#[derive(Default)]
struct ConnState {
    greeted: bool,
    subscribed: bool,
}

/// An answer, and whether the connection becomes a subscriber after it.
struct Reply {
    response: Response,
    subscribe: bool,
}

/// Answers one parsed line.
async fn respond(line: &str, state: &mut ConnState, shared: &Shared) -> Reply {
    let plain = |response| Reply {
        response,
        subscribe: false,
    };
    let request = match parse_request(line) {
        Ok(request) => request,
        Err(error) => return plain(error.into_response()),
    };
    let id = request.id;
    if shared.applies.as_ref().is_some_and(Applies::is_held_up) {
        return plain(Response::error(Some(id), ErrorCode::InvalidState, HELD_UP));
    }
    plain(match request.call {
        Call::Hello(params) if params.min_version > params.max_version => Response::error(
            Some(id),
            ErrorCode::InvalidParams,
            "`min_version` is above `max_version`",
        ),
        Call::Hello(params) => match SupportedVersions::CURRENT.negotiate(&params) {
            Some(version) => {
                state.greeted = true;
                let apply_bound_ms = match &shared.applies {
                    Some(applies) => {
                        let bound = applies.apply_bound().await;
                        Some(u64::try_from(bound.as_millis()).unwrap_or(u64::MAX))
                    }
                    None => None,
                };
                Response::ok(
                    id,
                    &HelloResult {
                        version,
                        daemon: env!("CARGO_PKG_VERSION").to_owned(),
                        apply_bound_ms,
                    },
                )
            }
            None => Response::error_with(
                Some(id),
                ErrorCode::UnsupportedVersion,
                format!(
                    "this daemon speaks protocol versions {} to {}; the client {} to {}",
                    SupportedVersions::CURRENT.min,
                    SupportedVersions::CURRENT.max,
                    params.min_version,
                    params.max_version
                ),
                &SupportedVersions::CURRENT,
            ),
        },
        _ if !state.greeted => Response::error(
            Some(id),
            ErrorCode::HelloRequired,
            "send `hello` before any other method",
        ),
        Call::Status(_) => Response::ok(
            id,
            &StatusResult {
                setup: shared.applies.as_ref().and_then(Applies::setup),
                paused: shared.pause.is_paused(),
                paused_since: shared.pause.since(),
                trial: shared.applies.as_ref().is_some_and(Applies::trial_running),
                revert_pending: shared.applies.as_ref().is_some_and(Applies::revert_pending),
                revert_failed: shared.applies.as_ref().and_then(Applies::revert_failed),
                revert_asked: shared.applies.as_ref().is_some_and(Applies::revert_asked),
            },
        ),
        Call::Pause(_) => pause_answer(id, shared.pause.pause(PAUSE_WAIT).await),
        Call::Resume(_) => pause_answer(id, shared.pause.resume()),
        Call::Apply(_) | Call::TrialApply(_) | Call::Confirm(_) | Call::Revert(_)
            if shared.applies.is_none() =>
        {
            Response::error(
                Some(id),
                ErrorCode::Internal,
                "this daemon has no display to apply layouts to",
            )
        }
        Call::Apply(params) => applies(shared).apply(id, params).await,
        Call::TrialApply(params) => applies(shared).trial_apply(id, params).await,
        Call::Confirm(_) => applies(shared).confirm(id).await,
        Call::Revert(_) => applies(shared).revert(id).await,
        Call::Subscribe(_) => {
            let subscribe = !state.subscribed;
            state.subscribed = true;
            return Reply {
                response: Response::ok(id, &crate::protocol::Empty {}),
                subscribe,
            };
        }
    })
}

fn applies(shared: &Shared) -> &Applies {
    shared.applies.as_ref().expect("checked by the caller")
}

fn pause_answer(id: u64, result: Result<(), PauseError>) -> Response {
    match result {
        Ok(()) => Response::ok(id, &crate::protocol::Empty {}),
        Err(PauseError::Persist { path, source }) => {
            tracing::error!(path = %path.display(), error = %source, "cannot keep the pause state in its file");
            Response::error(
                Some(id),
                ErrorCode::Internal,
                format!(
                    "cannot save the pause state in {}: {source}; the state did not change \
                     (remove that path if it is not a file)",
                    path.display()
                ),
            )
        }
        Err(PauseError::NotKept {
            path,
            source,
            apply_running,
        }) => {
            tracing::error!(path = %path.display(), error = %source, "cannot keep the pause state in its file");
            Response::error(
                Some(id),
                ErrorCode::Internal,
                format!(
                    "paused, but cannot save the pause state in {}: {source}; a restarted \
                     daemon reads what was saved before (remove that path if it is not a file){}",
                    path.display(),
                    if apply_running {
                        "; an apply the daemon started by itself is still running"
                    } else {
                        ""
                    }
                ),
            )
        }
        Err(PauseError::ResumedMeanwhile) => Response::error(
            Some(id),
            ErrorCode::InvalidState,
            "the daemon was resumed while this pause waited; it is active",
        ),
        Err(PauseError::ApplyStillRunning) => Response::error(
            Some(id),
            ErrorCode::Internal,
            "paused, but an apply the daemon started by itself is still running; it starts no new one",
        ),
    }
}

/// Why a connection ended.
enum Ended {
    /// The client closed it, or reading failed.
    Closed,
    /// The client does not read its answers.
    QueueFull,
}

fn enqueue(queue: &mpsc::Sender<Arc<[u8]>>, response: &Response) -> Result<(), Ended> {
    let mut line = serde_json::to_vec(response).map_err(|_| Ended::Closed)?;
    line.push(b'\n');
    queue.try_send(line.into()).map_err(|error| match error {
        mpsc::error::TrySendError::Full(_) => Ended::QueueFull,
        mpsc::error::TrySendError::Closed(_) => Ended::Closed,
    })
}

/// What a connection leaves outside its own task. Dropping it gives that up, also when the
/// task is dropped on shutdown: the writer would otherwise keep the socket open for as long
/// as the subscription holds a sender to its queue.
struct Link {
    events: Events,
    subscription: Option<u64>,
    writer: JoinHandle<()>,
}

impl Link {
    fn unsubscribe(&mut self) {
        if let Some(id) = self.subscription.take() {
            self.events.unsubscribe(id);
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.unsubscribe();
        self.writer.abort();
    }
}

async fn connection(
    stream: UnixStream,
    shared: Shared,
    idle_timeout: Duration,
    _permit: OwnedSemaphorePermit,
) {
    tracing::debug!("client connected");
    let (reader, mut writer) = stream.into_split();
    let (queue, mut outgoing) = mpsc::channel::<Arc<[u8]>>(OUTBOUND_QUEUE);
    let kick = Arc::new(Notify::new());
    // The writer may block on a client that does not read; only this connection waits.
    let writer = tokio::spawn(async move {
        while let Some(line) = outgoing.recv().await {
            if writer.write_all(&line).await.is_err() {
                break;
            }
        }
    });
    let mut link = Link {
        events: shared.events.clone(),
        subscription: None,
        writer,
    };
    // One deadline for the whole connection, from accept to the first good `hello`.
    let hello_deadline = tokio::time::Instant::now() + idle_timeout;
    let mut drain = false;
    tokio::select! {
        ended = read_requests(reader, &queue, &shared, &kick, hello_deadline, &mut link.subscription) => {
            match ended {
                // The client closed its sending side, perhaps right after a request: what
                // is queued for it is still written.
                Ended::Closed => drain = true,
                Ended::QueueFull => {
                    tracing::warn!("a client does not read its answers; disconnecting it");
                }
            }
        }
        () = kick.notified() => {}
        _ = &mut link.writer => {}
    }
    link.unsubscribe();
    if drain {
        // With every sender gone the writer ends once the queue is empty.
        drop(queue);
        if tokio::time::timeout(DRAIN_TIMEOUT, &mut link.writer)
            .await
            .is_err()
        {
            tracing::debug!("a client that closed its side does not read; giving up on it");
        }
    }
    drop(link);
    tracing::debug!("client disconnected");
}

async fn read_requests(
    reader: tokio::net::unix::OwnedReadHalf,
    queue: &mpsc::Sender<Arc<[u8]>>,
    shared: &Shared,
    kick: &Arc<Notify>,
    hello_deadline: tokio::time::Instant,
    subscription: &mut Option<u64>,
) -> Ended {
    let mut reader = BufReader::new(reader);
    let mut state = ConnState::default();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        // One byte more than the longest line, so a line without its newline within the
        // limit is told apart from one that ends exactly at it.
        let mut limited = (&mut reader).take(MAX_LINE_BYTES as u64 + 1);
        let line = limited.read_until(b'\n', &mut buf);
        // The deadline is not moved by requests: a client that never says hello is closed
        // however often it writes.
        let read = if state.greeted {
            line.await
        } else {
            match tokio::time::timeout_at(hello_deadline, line).await {
                Ok(read) => read,
                Err(_) => {
                    tracing::debug!("closing a connection that did not say hello in time");
                    return Ended::Closed;
                }
            }
        };
        if matches!(read, Ok(0) | Err(_)) {
            return Ended::Closed;
        }
        if buf.last() != Some(&b'\n') && buf.len() > MAX_LINE_BYTES {
            // Too long: say so, throw away the rest of the line, and carry on.
            let response = Response::error(
                None,
                ErrorCode::LineTooLong,
                format!("a request line is at most {MAX_LINE_BYTES} bytes"),
            );
            if let Err(ended) = enqueue(queue, &response) {
                return ended;
            }
            loop {
                buf.clear();
                match (&mut reader)
                    .take(MAX_LINE_BYTES as u64)
                    .read_until(b'\n', &mut buf)
                    .await
                {
                    Ok(0) | Err(_) => return Ended::Closed,
                    Ok(_) if buf.last() == Some(&b'\n') => break,
                    Ok(_) => {}
                }
            }
            continue;
        }
        let reply = match std::str::from_utf8(buf.trim_ascii_end()) {
            Ok(line) => respond(line, &mut state, shared).await,
            Err(_) => Reply {
                response: Response::error(None, ErrorCode::BadRequest, "not UTF-8"),
                subscribe: false,
            },
        };
        // The answer is queued before the connection is registered, so it precedes every
        // event.
        if let Err(ended) = enqueue(queue, &reply.response) {
            return ended;
        }
        if reply.subscribe {
            *subscription = Some(shared.events.subscribe(queue.clone(), kick.clone()));
        }
    }
}

/// Installs the SIGINT and SIGTERM handlers; the future resolves when one arrives, and one
/// more after that notifies `abandon`.
fn termination(abandon: Arc<Notify>) -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{Signal, SignalKind, signal};
    async fn next(interrupt: &mut Signal, terminate: &mut Signal) {
        tokio::select! {
            _ = interrupt.recv() => tracing::info!("interrupted"),
            _ = terminate.recv() => tracing::info!("terminated"),
        }
    }
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        next(&mut interrupt, &mut terminate).await;
        tokio::spawn(async move {
            next(&mut interrupt, &mut terminate).await;
            abandon.notify_one();
        });
    })
}

/// `crabrandr daemon`: serves on `socket` in the foreground until SIGINT or SIGTERM (a
/// second one cuts short the wait for a running apply), applying
/// layouts to the display `display` connects to, and the profile of each setup it sees
/// ([`MatchLoop`]), and keeping and restoring its workspaces ([`WmLoop`]).
pub fn run(
    socket: &Path,
    display: DisplayConfig,
    matching: MatchConfig,
    wm: WmConfig,
    listening: impl FnOnce(),
) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let stopped = runtime.block_on(async {
        let abandon = Arc::new(Notify::new());
        let shutdown = termination(abandon.clone())?;
        let mut server = Server::bind(socket)?;
        server.abandon = abandon;
        let events = server.events();
        // This is the one daemon on the socket, and clients can connect.
        listening();
        // The window manager task starts with the match-and-apply loop, once the display is
        // attached, and stops with the runtime.
        let restore = |server: &Server| {
            if let Some(applies) = server.applies.clone() {
                tokio::spawn(WmLoop::new(applies, events, wm).run());
            }
        };
        let stopped = run_server(server, Some(display), Some(matching), shutdown, restore).await?;
        anyhow::Ok(stopped)
    })?;
    stopped.shut_down(runtime);
    Ok(())
}

#[cfg(test)]
mod tests;
