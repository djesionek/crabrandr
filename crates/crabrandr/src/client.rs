//! A blocking client for the daemon protocol. Library code stays runtime-free
//! (IMPLEMENTATION §1), so this uses plain `std` sockets with timeouts.

use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

use anyhow::{Context, bail};
use serde_json::Value;

use crate::{
    paths::{self, RuntimeDirError},
    protocol::{
        Call, Event, HelloParams, HelloResult, MAX_LINE_BYTES, NoParams, PAUSE_WAIT, Request,
        Response, StatusResult,
    },
};

/// How long a request may wait for the daemon's answer.
pub const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    timeout: Duration,
    /// Events that arrived while waiting for an answer.
    events: VecDeque<Event>,
}

impl Client {
    /// Connects to the socket. `Ok(None)` when no daemon listens there. The directory of the
    /// socket must be private to the user, or this fails without connecting.
    pub fn connect(socket: &Path) -> anyhow::Result<Option<Self>> {
        Self::connect_with_timeout(socket, IO_TIMEOUT)
    }

    pub fn connect_with_timeout(socket: &Path, timeout: Duration) -> anyhow::Result<Option<Self>> {
        match paths::check_socket_dir(socket) {
            Ok(()) => {}
            Err(RuntimeDirError::Unreadable { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
        let stream = match UnixStream::connect(socket) {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(error).context(format!("cannot connect to {}", socket.display()));
            }
        };
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Some(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            next_id: 1,
            timeout,
            events: VecDeque::new(),
        }))
    }

    /// The next line from the daemon, as JSON.
    fn read_value(&mut self) -> anyhow::Result<Value> {
        let mut line = Vec::new();
        let read = (&mut self.reader)
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .context("the daemon did not answer")?;
        if read == 0 {
            bail!("the daemon closed the connection");
        }
        serde_json::from_slice(&line).context("unreadable daemon message")
    }

    /// Sends one request and returns its `result`; an error answer becomes an `Err`. Events
    /// that arrive first are kept for [`Client::next_event`].
    pub fn call(&mut self, call: Call) -> anyhow::Result<Value> {
        self.call_within(call, self.timeout)
    }

    /// [`Client::call`] with `timeout` as the wait for the answer.
    fn call_within(&mut self, call: Call, timeout: Duration) -> anyhow::Result<Value> {
        self.writer.set_read_timeout(Some(timeout))?;
        let result = self.call_inner(call);
        // The reader is a clone of the same socket; restore the usual wait.
        self.writer.set_read_timeout(Some(self.timeout))?;
        result
    }

    fn call_inner(&mut self, call: Call) -> anyhow::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request { id, call })?;
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .context("cannot reach the daemon")?;
        loop {
            let value = self.read_value()?;
            if value.get("id").is_none() && value.get("event").is_some() {
                self.events.push_back(serde_json::from_value(value)?);
                continue;
            }
            return match serde_json::from_value::<Response>(value)
                .context("unreadable daemon answer")?
            {
                Response::Ok { id: got, result } if got == id => Ok(result),
                // An error to a line the daemon could not read has no id.
                Response::Err { id: got, error } if got.is_none_or(|got| got == id) => {
                    bail!("the daemon refused: {} ({:?})", error.message, error.code)
                }
                _ => bail!("the daemon answered a different request"),
            };
        }
    }

    /// `hello`, with the versions this build speaks.
    pub fn hello(&mut self) -> anyhow::Result<HelloResult> {
        let result = self.call(Call::Hello(HelloParams::current()))?;
        Ok(serde_json::from_value(result)?)
    }

    pub fn status(&mut self) -> anyhow::Result<StatusResult> {
        Ok(serde_json::from_value(
            self.call(Call::Status(NoParams {}))?,
        )?)
    }

    /// `pause`: the daemon stops applying layouts by itself. Pausing a paused daemon is not
    /// an error.
    pub fn pause(&mut self) -> anyhow::Result<()> {
        // The daemon answers only once a running apply is done.
        let wait = pause_timeout(self.timeout);
        self.call_within(Call::Pause(NoParams {}), wait)?;
        Ok(())
    }

    /// `resume`, the opposite of [`Client::pause`].
    pub fn resume(&mut self) -> anyhow::Result<()> {
        self.call(Call::Resume(NoParams {}))?;
        Ok(())
    }

    /// `subscribe`: events arrive from now on, see [`Client::next_event`].
    pub fn subscribe(&mut self) -> anyhow::Result<()> {
        self.call(Call::Subscribe(NoParams {}))?;
        Ok(())
    }

    /// The next event, waiting for it. An event type this build does not know is
    /// [`Event::Unknown`].
    pub fn next_event(&mut self) -> anyhow::Result<Event> {
        if let Some(event) = self.events.pop_front() {
            return Ok(event);
        }
        let value = self.read_value()?;
        if value.get("id").is_none() && value.get("event").is_some() {
            Ok(serde_json::from_value(value)?)
        } else {
            bail!("the daemon sent an answer where an event was expected")
        }
    }
}

/// How long a client with the usual `timeout` waits for the answer to `pause`: the daemon
/// may hold it for [`PAUSE_WAIT`] while an apply finishes.
pub fn pause_timeout(timeout: Duration) -> Duration {
    timeout + PAUSE_WAIT
}

/// What `status` shows about the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningDaemon {
    /// The crabrandr version of the daemon.
    pub version: String,
    pub status: StatusResult,
}

/// Asks the daemon on `socket` for its state; `None` when none runs.
pub fn daemon_state(socket: &Path) -> anyhow::Result<Option<RunningDaemon>> {
    daemon_state_with_timeout(socket, IO_TIMEOUT)
}

pub fn daemon_state_with_timeout(
    socket: &Path,
    timeout: Duration,
) -> anyhow::Result<Option<RunningDaemon>> {
    let Some(mut client) = Client::connect_with_timeout(socket, timeout)? else {
        return Ok(None);
    };
    let hello = client.hello()?;
    let status = client.status()?;
    Ok(Some(RunningDaemon {
        version: hello.daemon,
        status,
    }))
}
