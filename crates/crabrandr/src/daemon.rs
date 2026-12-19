//! The daemon: a Unix socket server for the protocol in [`crate::protocol`] (R-DMN-6).
//!
//! This is the skeleton. It owns the socket (mode 0600, one daemon at a time, a stale
//! socket is replaced, the file is removed on exit), reads request lines, answers `hello`
//! and `status`, and answers every other method of the protocol with `not_implemented`.
//! The apply path comes with M2-04, the match-and-apply loop with M2-05, pause and resume
//! with M2-11.
//!
//! It runs on one tokio current-thread runtime (IMPLEMENTATION §1). [`Server::bind`] is
//! separate from [`Server::serve`]: once `bind` returns, clients can connect, so tests need
//! no sleeping to wait for the daemon.

use std::{
    fmt,
    fs::{self, Permissions},
    future::Future,
    io,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::UnixStream as StdUnixStream,
    },
    path::{Path, PathBuf},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    task::JoinSet,
};

use crate::protocol::{
    Call, ErrorCode, HelloResult, MAX_LINE_BYTES, PROTOCOL_VERSION, Response, StatusResult,
    parse_request,
};

/// Why the daemon could not take its socket.
#[derive(Debug)]
pub enum StartError {
    /// Another daemon answers on the socket.
    AlreadyRunning(PathBuf),
    /// The path exists and is not a socket; it is left alone.
    NotASocket(PathBuf),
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
            Self::NotASocket(path) => write!(
                f,
                "{} exists and is not a socket; remove it to start the daemon",
                path.display()
            ),
            // The cause is the error's source; `{:#}` appends it.
            Self::Io { path, .. } => write!(f, "cannot use {}", path.display()),
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Removes the socket file when the daemon stops, however it stops.
struct SocketFile(PathBuf);

impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.0.display(), %error, "cannot remove the socket");
        }
    }
}

/// A bound, listening socket.
pub struct Server {
    listener: UnixListener,
    // Declared after the listener, so the socket closes before its file goes.
    _file: SocketFile,
}

fn bind_listener(path: &Path) -> Result<std::os::unix::net::UnixListener, StartError> {
    let io_error = |source| StartError::Io {
        path: path.to_owned(),
        source,
    };
    match std::os::unix::net::UnixListener::bind(path) {
        Ok(listener) => return Ok(listener),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {}
        Err(error) => return Err(io_error(error)),
    }
    // Something is in the way: a live daemon, or what one left behind.
    match StdUnixStream::connect(path) {
        Ok(_) => return Err(StartError::AlreadyRunning(path.to_owned())),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) => {}
        Err(error) => return Err(io_error(error)),
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_socket() => {
            return Err(StartError::NotASocket(path.to_owned()));
        }
        Ok(_) => {
            tracing::info!(path = %path.display(), "removing a stale socket");
            if let Err(error) = fs::remove_file(path)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(io_error(error));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    std::os::unix::net::UnixListener::bind(path).map_err(io_error)
}

impl Server {
    /// Takes the socket at `path`: refuses when a daemon answers there, replaces a stale
    /// socket, and sets mode 0600. Must run inside the tokio runtime.
    pub fn bind(path: &Path) -> Result<Self, StartError> {
        let io_error = |source| StartError::Io {
            path: path.to_owned(),
            source,
        };
        let std_listener = bind_listener(path)?;
        // From here on the file is ours and goes away with `file`.
        let file = SocketFile(path.to_owned());
        fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(io_error)?;
        std_listener.set_nonblocking(true).map_err(io_error)?;
        let listener = UnixListener::from_std(std_listener).map_err(io_error)?;
        tracing::info!(path = %path.display(), "listening");
        Ok(Self {
            listener,
            _file: file,
        })
    }

    /// Serves clients until `shutdown` completes, then drops the connections and removes
    /// the socket file.
    pub async fn serve(self, shutdown: impl Future<Output = ()>) -> io::Result<()> {
        let mut connections = JoinSet::new();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        connections.spawn(connection(stream));
                    }
                    Err(error) if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted
                    ) => {}
                    Err(error) => return Err(error),
                },
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
        tracing::info!("shutting down");
        Ok(())
    }
}

/// Answers one parsed line. `greeted` records that this connection sent a good `hello`.
fn respond(line: &str, greeted: &mut bool) -> Response {
    let request = match parse_request(line) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let id = request.id;
    match request.call {
        Call::Hello(params) if params.version != PROTOCOL_VERSION => Response::error(
            Some(id),
            ErrorCode::UnsupportedVersion,
            format!(
                "protocol version {} is not supported; this daemon speaks {PROTOCOL_VERSION}",
                params.version
            ),
        ),
        Call::Hello(_) => {
            *greeted = true;
            Response::ok(
                id,
                &HelloResult {
                    version: PROTOCOL_VERSION,
                    daemon: env!("CARGO_PKG_VERSION").to_owned(),
                },
            )
        }
        _ if !*greeted => Response::error(
            Some(id),
            ErrorCode::HelloRequired,
            "send `hello` before any other method",
        ),
        Call::Status => Response::ok(
            id,
            &StatusResult {
                setup: None,
                paused: false,
                trial: false,
            },
        ),
        other => Response::error(
            Some(id),
            ErrorCode::NotImplemented,
            format!("`{}` is not implemented yet", method_name(&other)),
        ),
    }
}

fn method_name(call: &Call) -> &'static str {
    match call {
        Call::Hello(_) => "hello",
        Call::Status => "status",
        Call::Apply(_) => "apply",
        Call::TrialApply(_) => "trial_apply",
        Call::Confirm => "confirm",
        Call::Revert => "revert",
        Call::Pause => "pause",
        Call::Resume => "resume",
        Call::Subscribe => "subscribe",
    }
}

async fn write_response(
    writer: &mut (impl AsyncWriteExt + Unpin),
    response: &Response,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(response).map_err(io::Error::other)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await
}

async fn connection(stream: UnixStream) {
    tracing::debug!("client connected");
    if let Err(error) = converse(stream).await {
        tracing::debug!(%error, "client connection ended with an error");
    }
}

async fn converse(stream: UnixStream) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut greeted = false;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        // One byte more than the longest line, so a line without its newline within the
        // limit is told apart from one that ends exactly at it.
        let read = (&mut reader)
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut buf)
            .await?;
        if read == 0 {
            return Ok(());
        }
        if buf.last() != Some(&b'\n') && buf.len() > MAX_LINE_BYTES {
            // Too long: say so, throw away the rest of the line, and carry on.
            let response = Response::error(
                None,
                ErrorCode::LineTooLong,
                format!("a request line is at most {MAX_LINE_BYTES} bytes"),
            );
            write_response(&mut writer, &response).await?;
            loop {
                buf.clear();
                let read = (&mut reader)
                    .take(MAX_LINE_BYTES as u64)
                    .read_until(b'\n', &mut buf)
                    .await?;
                if read == 0 {
                    return Ok(());
                }
                if buf.last() == Some(&b'\n') {
                    break;
                }
            }
            continue;
        }
        let line = buf.trim_ascii_end();
        let response = match std::str::from_utf8(line) {
            Ok(line) => respond(line, &mut greeted),
            Err(_) => Response::error(None, ErrorCode::BadRequest, "not UTF-8"),
        };
        write_response(&mut writer, &response).await?;
    }
}

/// Installs the SIGINT and SIGTERM handlers; the future resolves when one arrives.
fn termination() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => tracing::info!("interrupted"),
            _ = terminate.recv() => tracing::info!("terminated"),
        }
    })
}

/// `crabrandr daemon`: serves on `socket` in the foreground until SIGINT or SIGTERM.
pub fn run(socket: &Path) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let shutdown = termination()?;
        let server = Server::bind(socket)?;
        server.serve(shutdown).await?;
        Ok(())
    })
}

#[cfg(test)]
mod tests;
