//! The daemon protocol: one JSON object per line over a Unix socket (SPEC §1, §3).
//!
//! A client sends `{"id": n, "method": "...", "params": {...}}` and receives
//! `{"id": n, "result": ...}` or `{"id": n, "error": {"code": "...", "message": "..."}}`.
//! After `subscribe`, the daemon also sends events `{"event": "...", ...}` on that
//! connection. A client sends `hello` first; the daemon refuses every other method until the
//! versions agree. The full description is in `docs/PROTOCOL.md`.

use crabrandr_core::model::Layout;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol version this build speaks. `hello` fails for any other value.
pub const PROTOCOL_VERSION: u32 = 1;

/// Longest request line the daemon reads, newline excluded.
pub const MAX_LINE_BYTES: usize = 1 << 20;

/// What an apply, a trial apply or a preview works on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    /// A saved profile, by name.
    Profile { name: String },
    /// A preset, by name (R-CHO-1).
    Preset { name: String },
    /// A layout the client built itself, such as the GUI editor's.
    Layout { layout: Layout },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloParams {
    /// The protocol version the client speaks.
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyParams {
    pub target: Target,
    /// Save the layout for the current setup after a successful apply (R-PROF-7).
    #[serde(default)]
    pub save: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialApplyParams {
    pub target: Target,
    /// Seconds until the daemon reverts on its own (R-GUI-3).
    pub timeout_secs: u32,
}

/// A request, without its id. `method` names the variant and `params` carries its fields;
/// methods without parameters accept a missing `params` or `{}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Call {
    Hello(HelloParams),
    Status,
    Apply(ApplyParams),
    TrialApply(TrialApplyParams),
    /// End a trial and keep (and save) the layout.
    Confirm,
    /// End a trial and restore the previous layout.
    Revert,
    Pause,
    Resume,
    /// Receive events on this connection.
    Subscribe,
}

/// Every method name, for telling an unknown method from malformed parameters.
pub const METHODS: [&str; 9] = [
    "hello",
    "status",
    "apply",
    "trial_apply",
    "confirm",
    "revert",
    "pause",
    "resume",
    "subscribe",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub call: Call,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    /// The protocol version the daemon speaks.
    pub version: u32,
    /// The crabrandr version of the daemon.
    pub daemon: String,
}

/// The connected setup as the daemon last saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupStatus {
    pub fingerprint: String,
    /// The saved profile with this fingerprint, if there is one.
    pub profile: Option<String>,
    /// Connected connectors, sorted.
    pub connectors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
    /// `None` until the daemon has read the display.
    pub setup: Option<SetupStatus>,
    pub paused: bool,
    /// A trial apply is waiting for `confirm` or `revert`.
    pub trial: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyResult {
    /// The layout was also saved for the setup.
    pub saved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialApplyResult {
    pub timeout_secs: u32,
}

/// The result of a method with nothing to report: `{}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

/// Machine-readable error code in an [`ErrorBody`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The line is not a JSON object with an `id` and a `method`.
    BadRequest,
    /// The line is longer than [`MAX_LINE_BYTES`].
    LineTooLong,
    UnknownMethod,
    /// The method exists, its `params` do not fit.
    InvalidParams,
    /// `hello` named a version the daemon does not speak.
    UnsupportedVersion,
    /// A method other than `hello` came first.
    HelloRequired,
    /// The method is part of the protocol, this daemon does not do it yet.
    NotImplemented,
    /// The state does not allow it, such as `confirm` without a trial.
    InvalidState,
    /// The apply failed; the message names the output and step (R-X11-3).
    ApplyFailed,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
}

/// A response. The id is `None` only when the request had none that could be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Response {
    Ok { id: u64, result: Value },
    Err { id: Option<u64>, error: ErrorBody },
}

impl Response {
    pub fn ok<T: Serialize>(id: u64, result: &T) -> Self {
        match serde_json::to_value(result) {
            Ok(result) => Self::Ok { id, result },
            Err(e) => Self::error(Some(id), ErrorCode::Internal, e.to_string()),
        }
    }

    pub fn error(id: Option<u64>, code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Err {
            id,
            error: ErrorBody {
                code,
                message: message.into(),
            },
        }
    }
}

/// Who changed the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    Daemon,
    Client,
    External,
}

/// How a trial ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialOutcome {
    Confirmed,
    Reverted,
    TimedOut,
}

/// A message the daemon sends on a subscribed connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// A debounced setup change was detected.
    SetupChanged {
        setup: SetupStatus,
    },
    Applied {
        by: Actor,
        /// The profile that was applied, if the layout came from one.
        profile: Option<String>,
    },
    /// An apply failed (R-X11-3).
    ApplyFailed {
        output: Option<String>,
        step: Option<String>,
        message: String,
    },
    TrialStarted {
        timeout_secs: u32,
    },
    TrialEnded {
        outcome: TrialOutcome,
    },
    Paused,
    Resumed,
}

/// Why a request line could not become a [`Request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub id: Option<u64>,
    pub code: ErrorCode,
    pub message: String,
}

impl ParseError {
    pub fn into_response(self) -> Response {
        Response::error(self.id, self.code, self.message)
    }
}

/// Parses one request line, telling a malformed line from an unknown method and from
/// parameters that do not fit.
pub fn parse_request(line: &str) -> Result<Request, ParseError> {
    let bad = |id, code, message: String| ParseError { id, code, message };
    let mut value: Value = serde_json::from_str(line)
        .map_err(|e| bad(None, ErrorCode::BadRequest, format!("not JSON: {e}")))?;
    let Some(object) = value.as_object() else {
        return Err(bad(None, ErrorCode::BadRequest, "not a JSON object".into()));
    };
    let Some(id) = object.get("id").and_then(Value::as_u64) else {
        return Err(bad(
            None,
            ErrorCode::BadRequest,
            "`id` must be a non-negative integer".into(),
        ));
    };
    let Some(method) = object
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Err(bad(
            Some(id),
            ErrorCode::BadRequest,
            "`method` must be a string".into(),
        ));
    };
    if !METHODS.contains(&method.as_str()) {
        return Err(bad(
            Some(id),
            ErrorCode::UnknownMethod,
            format!("unknown method `{method}`"),
        ));
    }
    // `"params": {}` means no parameters, as a missing `params` does.
    if let Some(object) = value.as_object_mut()
        && object
            .get("params")
            .is_some_and(|p| p.as_object().is_some_and(|o| o.is_empty()))
    {
        object.remove("params");
    }
    serde_json::from_value(value).map_err(|e| {
        bad(
            Some(id),
            ErrorCode::InvalidParams,
            format!("bad params for `{method}`: {e}"),
        )
    })
}

#[cfg(test)]
mod tests;
