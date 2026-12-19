//! Error type of the i3 IPC client.

/// Everything that can go wrong while talking to i3.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The socket could not be reached or failed while reading or writing.
    #[error("i3 IPC I/O error: {0}")]
    Io(std::io::Error),
    /// i3 did not answer within the configured timeout. The connection is dropped,
    /// because a late reply would otherwise be mistaken for the next one.
    #[error("i3 did not answer in time")]
    Timeout,
    /// The socket path is unknown: `I3SOCK` is unset and `i3 --get-socketpath` failed.
    #[error("cannot determine the i3 socket path")]
    NoSocketPath,
    /// The peer sent something that is not the i3 IPC framing.
    #[error("i3 IPC protocol error: {0}")]
    Protocol(String),
    /// A reply or event payload was not the expected JSON.
    #[error("cannot parse i3 reply: {0}")]
    Parse(#[from] serde_json::Error),
    /// i3 answered a request with `success: false`.
    #[error("i3 rejected the request: {0}")]
    Rejected(String),
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        match e.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => Error::Timeout,
            _ => Error::Io(e),
        }
    }
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, Error>;
