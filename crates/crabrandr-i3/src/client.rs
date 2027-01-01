//! Blocking request/reply client.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::frame::{read_message, write_message};
use crate::types::{CommandOutcome, Config, Node, Output, Workspace};

pub(crate) const RUN_COMMAND: u32 = 0;
pub(crate) const GET_WORKSPACES: u32 = 1;
pub(crate) const SUBSCRIBE: u32 = 2;
pub(crate) const GET_OUTPUTS: u32 = 3;
pub(crate) const GET_TREE: u32 = 4;
pub(crate) const GET_CONFIG: u32 = 9;
pub(crate) const SEND_TICK: u32 = 10;

/// Finds the i3 socket: `$I3SOCK`, else the output of `i3 --get-socketpath`.
pub fn socket_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("I3SOCK").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let out = Command::new("i3")
        .arg("--get-socketpath")
        .output()
        .map_err(|_| Error::NoSocketPath)?;
    let text = String::from_utf8_lossy(&out.stdout);
    let path = text.trim();
    if out.status.success() && !path.is_empty() {
        Ok(PathBuf::from(path))
    } else {
        Err(Error::NoSocketPath)
    }
}

pub(crate) fn set_timeouts(stream: &UnixStream, timeout: Option<Duration>) -> Result<()> {
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    Ok(())
}

fn open_stream(path: &Path, timeout: Duration) -> Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    set_timeouts(&stream, Some(timeout))?;
    Ok(stream)
}

#[cfg(target_os = "linux")]
fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let peer = rustix::net::sockopt::socket_peercred(stream).ok()?;
    u32::try_from(peer.pid.as_raw_pid()).ok()
}

#[cfg(not(target_os = "linux"))]
fn peer_pid(_: &UnixStream) -> Option<u32> {
    None
}

#[derive(Deserialize)]
pub(crate) struct SuccessReply {
    pub success: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// Sends one request on `stream` and returns the reply payload, skipping any event
/// messages that arrive first.
pub(crate) fn exchange(stream: &mut UnixStream, kind: u32, payload: &[u8]) -> Result<Vec<u8>> {
    write_message(stream, kind, payload)?;
    loop {
        let (reply_kind, body) = read_message(stream)?;
        if reply_kind & 0x8000_0000 != 0 {
            continue;
        }
        if reply_kind != kind {
            return Err(Error::Protocol(format!(
                "reply type {reply_kind} to request type {kind}"
            )));
        }
        return Ok(body);
    }
}

/// A connection for queries and commands. If i3 went away, the next call reconnects;
/// queries are retried once on the fresh connection.
#[derive(Debug)]
pub struct Client {
    path: PathBuf,
    /// Look the socket path up again on every reconnect (a full i3 restart changes it).
    discover: bool,
    timeout: Duration,
    stream: Option<UnixStream>,
}

/// How long a request waits for i3 unless [`Client::set_timeout`] says otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

impl Client {
    /// Connects to the socket found by [`socket_path`].
    pub fn connect() -> Result<Client> {
        let mut client = Client::connect_to(socket_path()?)?;
        client.discover = true;
        Ok(client)
    }

    /// Connects to a specific socket.
    pub fn connect_to(path: impl AsRef<Path>) -> Result<Client> {
        let path = path.as_ref().to_path_buf();
        let stream = open_stream(&path, DEFAULT_TIMEOUT)?;
        Ok(Client {
            path,
            discover: false,
            timeout: DEFAULT_TIMEOUT,
            stream: Some(stream),
        })
    }

    /// The process id of the peer of the current connection, which is i3; `None` while not
    /// connected, and where the system cannot tell. It says who answered the last request.
    pub fn peer_pid(&self) -> Option<u32> {
        peer_pid(self.stream.as_ref()?)
    }

    /// Bounds every write and read; exceeding it yields [`Error::Timeout`]. Connecting is
    /// not bounded by this.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
        if let Some(stream) = &self.stream {
            let _ = set_timeouts(stream, Some(timeout));
        }
    }

    fn request(&mut self, kind: u32, payload: &[u8], retry: bool) -> Result<Vec<u8>> {
        let had_stream = self.stream.is_some();
        match self.try_request(kind, payload) {
            Err(Error::Io(_)) if retry && had_stream => self.try_request(kind, payload),
            other => other,
        }
    }

    fn try_request(&mut self, kind: u32, payload: &[u8]) -> Result<Vec<u8>> {
        if self.stream.is_none() {
            if self.discover {
                self.path = socket_path()?;
            }
            self.stream = Some(open_stream(&self.path, self.timeout)?);
        }
        let stream = self.stream.as_mut().expect("connected above");
        let result = exchange(stream, kind, payload);
        if matches!(
            result,
            Err(Error::Io(_) | Error::Protocol(_) | Error::Timeout)
        ) {
            self.stream = None;
        }
        result
    }

    /// `RUN_COMMAND`: runs i3 commands; one outcome per command. Not retried after a
    /// connection failure, because the command may already have run.
    pub fn run_command(&mut self, command: &str) -> Result<Vec<CommandOutcome>> {
        let body = self.request(RUN_COMMAND, command.as_bytes(), false)?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// `SEND_TICK`: i3 sends a tick event carrying `payload` to every subscriber, after the
    /// events it sent before. Not retried: a tick lost with the connection is not awaited.
    pub fn send_tick(&mut self, payload: &str) -> Result<()> {
        let body = self.request(SEND_TICK, payload.as_bytes(), false)?;
        let reply: SuccessReply = serde_json::from_slice(&body)?;
        if reply.success {
            Ok(())
        } else {
            Err(Error::Rejected(
                reply.error.unwrap_or_else(|| "send_tick failed".into()),
            ))
        }
    }

    /// `GET_TREE`: the root container with all descendants.
    pub fn get_tree(&mut self) -> Result<Node> {
        let body = self.request(GET_TREE, b"", true)?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// `GET_WORKSPACES`.
    pub fn get_workspaces(&mut self) -> Result<Vec<Workspace>> {
        let body = self.request(GET_WORKSPACES, b"", true)?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// `GET_CONFIG`.
    pub fn get_config(&mut self) -> Result<Config> {
        let body = self.request(GET_CONFIG, b"", true)?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// `GET_OUTPUTS`.
    pub fn get_outputs(&mut self) -> Result<Vec<Output>> {
        let body = self.request(GET_OUTPUTS, b"", true)?;
        Ok(serde_json::from_slice(&body)?)
    }
}
