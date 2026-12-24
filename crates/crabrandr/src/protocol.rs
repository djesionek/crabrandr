//! The daemon protocol: one JSON object per line over a Unix socket (SPEC §1, §3).
//!
//! A client sends `{"id": n, "method": "...", "params": {...}}` and receives
//! `{"id": n, "result": ...}` or `{"id": n, "error": {"code": "...", "message": "..."}}`.
//! After `subscribe`, the daemon also sends events `{"event": "...", ...}` on that
//! connection. A client sends `hello` first; the daemon refuses every other method until a
//! version is agreed. The compatibility rules and the full description are in
//! `docs/PROTOCOL.md`.

use crabrandr_core::{
    backend::{ApplyError, ApplyStep, BackendError},
    model::{ConnectorName, Layout, MonitorId},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The newest protocol version this build speaks.
pub const PROTOCOL_VERSION: u32 = 1;

/// The oldest protocol version this build speaks.
pub const MIN_PROTOCOL_VERSION: u32 = 1;

/// Connections the daemon serves at once. A client over the limit gets one
/// `too_many_connections` error and is disconnected.
pub const MAX_CONNECTIONS: usize = 64;

/// How long a connection may stay silent before `hello` before the daemon closes it, so idle
/// connections cannot hold every slot.
pub const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The longest the daemon holds the answer to `pause` while an apply is running. A client
/// waits this long on top of its usual timeout for that answer.
pub const PAUSE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long the daemon keeps writing queued answers to a client that has closed its sending
/// side (half-close) before it gives up on it.
pub const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Lines (answers and events) the daemon queues for one connection. A connection whose queue
/// is full, because the client does not read, is disconnected.
pub const OUTBOUND_QUEUE: usize = 64;

/// Longest request line the daemon reads, newline excluded.
pub const MAX_LINE_BYTES: usize = 1 << 20;

/// What an apply, a trial apply or a preview works on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    /// A saved profile, by name.
    Profile { name: String },
    /// A preset, by name (R-CHO-1).
    Preset { name: String },
    /// A layout the client built itself, such as the GUI editor's.
    Layout { layout: Layout },
}

/// The params of a method that takes none: `{}`. Anything inside is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoParams {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloParams {
    /// The oldest protocol version the client speaks.
    pub min_version: u32,
    /// The newest protocol version the client speaks.
    pub max_version: u32,
}

impl HelloParams {
    /// What this build speaks.
    pub fn current() -> Self {
        Self {
            min_version: MIN_PROTOCOL_VERSION,
            max_version: PROTOCOL_VERSION,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyParams {
    pub target: Target,
    /// Save the layout for the current setup after a successful apply (R-PROF-7).
    #[serde(default)]
    pub save: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialApplyParams {
    pub target: Target,
    /// Seconds until the daemon reverts on its own (R-GUI-3).
    pub timeout_secs: u32,
    /// The connected monitors the layout was made for (R-GUI-8): when the daemon finds
    /// others right before the apply, after the `pre_apply` hooks, nothing is applied and
    /// the answer is `setup_changed`. Absent: not checked, as before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<Vec<ExpectedMonitor>>,
}

/// One monitor a layout was made for, on its connector (`expect` of `trial_apply`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedMonitor {
    pub monitor: MonitorId,
    pub connector: ConnectorName,
}

/// A request, without its id. `method` names the variant and `params` carries its fields.
/// Every method has a params object; one without parameters has [`NoParams`], and a missing
/// `params` is read as `{}`. Unknown fields in `params` are refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Call {
    Hello(HelloParams),
    Status(NoParams),
    Apply(ApplyParams),
    TrialApply(TrialApplyParams),
    /// End a trial and keep (and save) the layout.
    Confirm(NoParams),
    /// End a trial and restore the previous layout.
    Revert(NoParams),
    Pause(NoParams),
    Resume(NoParams),
    /// Receive events on this connection.
    Subscribe(NoParams),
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

/// Result objects may gain fields in later versions; clients ignore the ones they do not
/// know, so none of the result types refuses unknown fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    /// The protocol version both sides speak: the highest in both ranges.
    pub version: u32,
    /// The crabrandr version of the daemon.
    pub daemon: String,
    /// The longest, in milliseconds, that a request to apply sent now may take to be
    /// answered: the applies queued ahead of it and its own, each with its hooks. Absent
    /// from a daemon older than this field, or one with no display to apply to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_bound_ms: Option<u64>,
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
    /// Unix seconds since when the daemon is paused; absent while it is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_since: Option<u64>,
    /// A trial apply is waiting for `confirm` or `revert`, or, with `revert_pending`, for
    /// the display to be taken back.
    pub trial: bool,
    /// The trial is to be taken back (its time is up, a `revert` asked, or a connection was
    /// lost), but that has not worked yet; it happens as soon as it can. Sent only when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub revert_pending: bool,
    /// The last trial could not be taken back and never will be (the layout before it
    /// cannot be applied, say): its layout is still shown. Says why; sent until something is applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_failed: Option<String>,
    /// What `revert_pending` or `revert_failed` is about was asked for by a `revert` before
    /// the trial's deadline, so it is not put down to the time being up. Sent only when
    /// true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub revert_asked: bool,
}

/// The result of `apply`, and of a `confirm` that kept the trial's layout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyResult {
    /// The layout is saved as the profile for the setup (R-PROF-7): written now, or that
    /// profile held it already.
    pub saved: bool,
    /// That profile, when `saved`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// How it was saved, when `saved`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save: Option<SaveKind>,
    /// The fingerprint of the setup the layout was applied to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// Problems that did not make the request fail, for the client to show as warnings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// How an applied layout was saved (R-PROF-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveKind {
    /// The profile for the setup held this layout already; nothing was written.
    Unchanged,
    /// No profile matched the setup; one was created.
    Created,
    /// The layout replaced that of the profile matching the setup.
    Replaced,
}

/// The result of `revert`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevertResult {
    /// Problems that did not make the revert fail, for the client to show as warnings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialApplyResult {
    pub timeout_secs: u32,
    /// Stored modes the panel does not offer, for which its preferred mode is on trial
    /// (R-PROF-1), one line each for the client to show. Absent when there are none, and
    /// from a daemon older than the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panel_modes: Vec<String>,
}

/// The result of a method with nothing to report: `{}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

/// Machine-readable error code in an [`ErrorBody`]. A client treats a code it does not know
/// as a generic failure: it reads as [`ErrorCode::Unknown`], never as a parse error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The line is not a JSON object with an `id` and a `method`.
    BadRequest,
    /// The line is longer than [`MAX_LINE_BYTES`].
    LineTooLong,
    UnknownMethod,
    /// The method exists, its `params` do not fit or contain a field it does not know.
    InvalidParams,
    /// `hello` named no version the daemon speaks; `data` is [`SupportedVersions`].
    UnsupportedVersion,
    /// A method other than `hello` came first.
    HelloRequired,
    /// The method is part of the protocol, this daemon does not do it yet.
    NotImplemented,
    /// The state does not allow it, such as `confirm` without a trial.
    InvalidState,
    /// The apply failed; `data` is an [`ApplyFailure`] (R-X11-3).
    ApplyFailed,
    /// The daemon serves [`MAX_CONNECTIONS`] clients already.
    TooManyConnections,
    /// The connected monitors are not those of `expect`: nothing was applied (R-GUI-8).
    SetupChanged,
    Internal,
    /// Any code this build does not know. The daemon never sends it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    /// Structured detail for the codes that have it; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ErrorBody {
    /// The supported range of an `unsupported_version` error.
    pub fn supported_versions(&self) -> Option<SupportedVersions> {
        serde_json::from_value(self.data.clone()?).ok()
    }

    /// The detail of an `apply_failed` error.
    pub fn apply_failure(&self) -> Option<ApplyFailure> {
        serde_json::from_value(self.data.clone()?).ok()
    }
}

/// The protocol versions a daemon speaks (`data` of `unsupported_version`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupportedVersions {
    pub min: u32,
    pub max: u32,
}

impl SupportedVersions {
    pub const CURRENT: Self = Self {
        min: MIN_PROTOCOL_VERSION,
        max: PROTOCOL_VERSION,
    };

    /// The highest version both sides speak.
    pub fn negotiate(self, client: &HelloParams) -> Option<u32> {
        let high = self.max.min(client.max_version);
        let low = self.min.max(client.min_version);
        (low <= high).then_some(high)
    }
}

/// What state a failed apply left the screen in (R-X11-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rollback {
    /// Refused before anything changed; there was nothing to restore.
    NotNeeded,
    /// A step failed and the previous layout was restored.
    Succeeded,
    /// A step failed and restoring failed too: the layout may be partly applied.
    Failed,
    /// The connection was lost during the apply: the state is unknown.
    Unknown,
}

/// Where an apply failed (R-X11-3): `data` of an `apply_failed` error, and the fields of the
/// `apply_failed` event next to its message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyFailure {
    /// The output the failure belongs to; null when it belongs to none.
    pub output: Option<String>,
    /// The step that failed ([`step_name`]); null for a layout refused before any step.
    pub step: Option<String>,
    pub rollback: Rollback,
}

impl ApplyFailure {
    /// A request refused before anything changed and before any step: no such profile, a
    /// layout for other monitors, the display unreadable.
    pub const REFUSED: Self = Self {
        output: None,
        step: None,
        rollback: Rollback::NotNeeded,
    };
}

impl From<&ApplyError> for ApplyFailure {
    fn from(error: &ApplyError) -> Self {
        let output = |output: &Option<crabrandr_core::model::ConnectorName>| {
            output.as_ref().map(ToString::to_string)
        };
        match error {
            ApplyError::NoEnabledOutput | ApplyError::Backend(BackendError::Request(_)) => {
                Self::REFUSED
            }
            ApplyError::Rejected { output: on, .. } => Self {
                output: output(on),
                ..Self::REFUSED
            },
            ApplyError::StepFailed {
                output: on, step, ..
            } => Self {
                output: output(on),
                step: Some(step_name(*step).to_owned()),
                rollback: Rollback::Succeeded,
            },
            ApplyError::RollbackFailed {
                output: on, step, ..
            } => Self {
                output: output(on),
                step: Some(step_name(*step).to_owned()),
                rollback: Rollback::Failed,
            },
            ApplyError::Backend(BackendError::ConnectionLost(_)) => Self {
                rollback: Rollback::Unknown,
                ..Self::REFUSED
            },
        }
    }
}

/// The name of a step in [`ApplyFailure::step`]: `disable`, `screen_size`, `scale`,
/// `configure` or `primary`.
pub fn step_name(step: ApplyStep) -> &'static str {
    match step {
        ApplyStep::Disable => "disable",
        ApplyStep::ScreenSize => "screen_size",
        ApplyStep::Scale => "scale",
        ApplyStep::Configure => "configure",
        ApplyStep::Primary => "primary",
    }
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
                data: None,
            },
        }
    }

    /// An error with structured detail.
    pub fn error_with<T: Serialize>(
        id: Option<u64>,
        code: ErrorCode,
        message: impl Into<String>,
        data: &T,
    ) -> Self {
        Self::Err {
            id,
            error: ErrorBody {
                code,
                message: message.into(),
                data: serde_json::to_value(data).ok(),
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
    /// An actor this build does not know (compatibility rule 3); never sent.
    #[serde(other)]
    Unknown,
}

/// How a trial ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialOutcome {
    Confirmed,
    Reverted,
    TimedOut,
    /// The trial was to be taken back (its time was up, or a `revert` asked), but it could
    /// not be and never will be: its layout is still shown, unsaved. The event's `message`
    /// says why.
    RevertFailed,
    /// An outcome this build does not know (compatibility rule 3); never sent.
    #[serde(other)]
    Unknown,
}

/// A message the daemon sends on a subscribed connection. It has no `id`. A client reads an
/// event type it does not know as [`Event::Unknown`], never as a parse error, and ignores
/// fields it does not know.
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
        message: String,
        #[serde(flatten)]
        failure: ApplyFailure,
    },
    TrialStarted {
        timeout_secs: u32,
    },
    TrialEnded {
        outcome: TrialOutcome,
        /// Why, for [`TrialOutcome::RevertFailed`]; absent otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Paused,
    Resumed,
    /// Any event type this build does not know. The daemon never sends it.
    #[serde(other)]
    Unknown,
}

impl Event {
    /// `trial_ended` with `outcome` and no message.
    pub fn trial_ended(outcome: TrialOutcome) -> Self {
        Self::TrialEnded {
            outcome,
            message: None,
        }
    }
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

/// Fails on an object that has the same key twice, anywhere in the document: `serde_json`
/// would silently keep the last one.
struct NoDuplicateKeys;

impl<'de> Deserialize<'de> for NoDuplicateKeys {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, SeqAccess, Visitor};
        struct Walk;
        impl<'de> Visitor<'de> for Walk {
            type Value = NoDuplicateKeys;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<NoDuplicateKeys>()?.is_some() {}
                Ok(NoDuplicateKeys)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen = std::collections::HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(A::Error::custom(format!("duplicate key `{key}`")));
                    }
                    map.next_value::<NoDuplicateKeys>()?;
                }
                Ok(NoDuplicateKeys)
            }
        }
        deserializer.deserialize_any(Walk)
    }
}

/// Parses one request line, telling a malformed line from an unknown method and from
/// parameters that do not fit. Fields the protocol does not know, in the request or in its
/// params, are refused as `invalid_params`; `params` that is not an object is too; an object
/// with a duplicate key anywhere is a `bad_request`.
pub fn parse_request(line: &str) -> Result<Request, ParseError> {
    let bad = |id, code, message: String| ParseError { id, code, message };
    let mut value: Value = serde_json::from_str(line)
        .map_err(|e| bad(None, ErrorCode::BadRequest, format!("not JSON: {e}")))?;
    let Some(object) = value.as_object_mut() else {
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
    if let Err(error) = serde_json::from_str::<NoDuplicateKeys>(line) {
        return Err(bad(Some(id), ErrorCode::BadRequest, error.to_string()));
    }
    if !METHODS.contains(&method.as_str()) {
        return Err(bad(
            Some(id),
            ErrorCode::UnknownMethod,
            format!("unknown method `{method}`"),
        ));
    }
    if let Some(key) = object
        .keys()
        .find(|k| !matches!(k.as_str(), "id" | "method" | "params"))
    {
        return Err(bad(
            Some(id),
            ErrorCode::InvalidParams,
            format!("unknown field `{key}` in the request of `{method}`"),
        ));
    }
    // A struct would also accept an array here, so the shape is checked first.
    match object.get("params") {
        None => {
            object.insert("params".into(), Value::Object(Default::default()));
        }
        Some(Value::Object(_)) => {}
        Some(_) => {
            return Err(bad(
                Some(id),
                ErrorCode::InvalidParams,
                format!("`params` of `{method}` must be an object"),
            ));
        }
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
