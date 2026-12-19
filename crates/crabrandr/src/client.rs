//! A blocking client for the daemon protocol. Library code stays runtime-free
//! (IMPLEMENTATION §1), so this uses plain `std` sockets with timeouts.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

use anyhow::{Context, bail};
use serde_json::Value;

use crate::protocol::{
    Call, HelloParams, HelloResult, MAX_LINE_BYTES, PROTOCOL_VERSION, Request, Response,
    StatusResult,
};

/// How long a request may wait for the daemon's answer.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    /// Connects to the socket. `Ok(None)` when no daemon listens there.
    pub fn connect(socket: &Path) -> anyhow::Result<Option<Self>> {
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
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        Ok(Some(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            next_id: 1,
        }))
    }

    /// Sends one request and returns its `result`; an error answer becomes an `Err`.
    pub fn call(&mut self, call: Call) -> anyhow::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request { id, call })?;
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .context("cannot reach the daemon")?;
        let mut answer = Vec::new();
        let read = self
            .reader
            .take_line(&mut answer)
            .context("the daemon did not answer")?;
        if read == 0 {
            bail!("the daemon closed the connection");
        }
        match serde_json::from_slice::<Response>(&answer).context("unreadable daemon answer")? {
            Response::Ok { id: got, result } if got == id => Ok(result),
            Response::Err { error, .. } => {
                bail!("the daemon refused: {} ({:?})", error.message, error.code)
            }
            _ => bail!("the daemon answered a different request"),
        }
    }

    /// `hello`, with the version this build speaks.
    pub fn hello(&mut self) -> anyhow::Result<HelloResult> {
        let result = self.call(Call::Hello(HelloParams {
            version: PROTOCOL_VERSION,
        }))?;
        Ok(serde_json::from_value(result)?)
    }

    pub fn status(&mut self) -> anyhow::Result<StatusResult> {
        Ok(serde_json::from_value(self.call(Call::Status)?)?)
    }
}

/// One bounded line read, so a broken daemon cannot fill memory.
trait TakeLine {
    fn take_line(&mut self, buf: &mut Vec<u8>) -> std::io::Result<usize>;
}

impl<R: BufRead> TakeLine for R {
    fn take_line(&mut self, buf: &mut Vec<u8>) -> std::io::Result<usize> {
        use std::io::Read;
        self.by_ref()
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', buf)
    }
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
    let Some(mut client) = Client::connect(socket)? else {
        return Ok(None);
    };
    let hello = client.hello()?;
    let status = client.status()?;
    Ok(Some(RunningDaemon {
        version: hello.daemon,
        status,
    }))
}
