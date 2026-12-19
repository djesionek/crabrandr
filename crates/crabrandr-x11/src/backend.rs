//! [`X11Backend`]: reads the RandR state of a screen over an X11 connection.
//!
//! Requests go out through `x11rb`, in Rust; neither the `xrandr` binary nor a C library
//! is involved. The replies are copied into a [`RandrState`] and handed to
//! [`translate`](crate::translate), so everything past the wire is testable without a
//! server.

use std::sync::OnceLock;

use crabrandr_core::backend::{ApplyError, BackendError, DisplayBackend, EventReceiver};
use crabrandr_core::model::{Output, ResolvedLayout};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::errors::{ConnectError, ConnectionError, ReplyError};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use crate::state::{CrtcInfo, ModeInfo, OutputInfo, Property, RandrState};
use crate::translate;

/// The oldest RandR version that has everything a query reads: the current screen
/// resources without a re-probe, the primary output and CRTC transforms (RandR 1.3).
///
/// It is also the version the backend announces. A server hides non-desktop outputs, such
/// as VR headsets, from clients older than RandR 1.6 by reporting them disconnected, so
/// they never end up in a desktop layout.
const MIN_VERSION: (u32, u32) = (1, 3);

/// How often a query starts over when the configuration changed while it was read.
const ATTEMPTS: usize = 4;

/// EDIDs are at most 256 blocks of 128 bytes; this reads that much in 32-bit units.
const EDID_LENGTH: u32 = 256 * 128 / 4;

/// Why [`X11Backend::connect`] failed.
#[derive(Debug, thiserror::Error)]
pub enum X11ConnectError {
    #[error("cannot connect to the X server: {0}")]
    Connect(#[from] ConnectError),
    #[error("lost the connection to the X server: {0}")]
    Connection(#[from] ConnectionError),
    #[error("cannot query the RandR version: {0}")]
    Version(#[from] ReplyError),
    #[error("the X server has no RandR extension")]
    NoRandr,
    #[error(
        "the X server offers RandR {major}.{minor}, crabrandr needs {}.{} or later",
        MIN_VERSION.0,
        MIN_VERSION.1
    )]
    RandrTooOld { major: u32, minor: u32 },
}

/// A RandR display backend on one X11 screen.
///
/// Only [`query`](DisplayBackend::query) is implemented so far. [`apply`](DisplayBackend::apply)
/// refuses every layout with [`ApplyError::Rejected`] before sending anything, and
/// [`subscribe`](DisplayBackend::subscribe) fails with [`BackendError::Request`]; both
/// errors say that the feature is not implemented yet.
pub struct X11Backend {
    connection: RustConnection,
    root: xproto::Window,
    /// Set by the first call that loses the connection; every later call returns it.
    lost: OnceLock<BackendError>,
}

impl X11Backend {
    /// Connects to `display`, or to `$DISPLAY` when `None`, and checks that the server
    /// offers RandR 1.3 or later.
    pub fn connect(display: Option<&str>) -> Result<Self, X11ConnectError> {
        let (connection, screen) = x11rb::connect(display)?;
        if connection
            .extension_information(randr::X11_EXTENSION_NAME)?
            .is_none()
        {
            return Err(X11ConnectError::NoRandr);
        }
        let version = connection
            .randr_query_version(MIN_VERSION.0, MIN_VERSION.1)?
            .reply()?;
        if (version.major_version, version.minor_version) < MIN_VERSION {
            return Err(X11ConnectError::RandrTooOld {
                major: version.major_version,
                minor: version.minor_version,
            });
        }
        let root = connection.setup().roots[screen].root;
        Ok(Self {
            connection,
            root,
            lost: OnceLock::new(),
        })
    }

    /// Fails with the stored error once the connection is lost; records a newly lost one.
    fn guard<T>(&self, call: impl FnOnce() -> Result<T, BackendError>) -> Result<T, BackendError> {
        if let Some(lost) = self.lost.get() {
            return Err(lost.clone());
        }
        let result = call();
        if let Err(error @ BackendError::ConnectionLost(_)) = &result {
            let _ = self.lost.set(error.clone());
        }
        result
    }

    /// Reads a consistent [`RandrState`], starting over when the configuration changes
    /// between the requests.
    fn read_state(&self) -> Result<RandrState, BackendError> {
        let mut attempt = 1;
        loop {
            match self.read_state_once()? {
                Read::Done(state) => return Ok(state),
                Read::Changed(reason) if attempt == ATTEMPTS => {
                    return Err(BackendError::Request(format!(
                        "the configuration kept changing while it was read: {reason}"
                    )));
                }
                Read::Changed(_) => attempt += 1,
            }
        }
    }

    /// One pass: the screen resources first, then everything they list, pipelined.
    fn read_state_once(&self) -> Result<Read, BackendError> {
        let conn = &self.connection;
        let edid_atom = conn.intern_atom(true, b"EDID").map_err(lost)?;
        let resources = conn
            .randr_get_screen_resources_current(self.root)
            .map_err(lost)?;
        let primary = conn.randr_get_output_primary(self.root).map_err(lost)?;
        let edid_atom = edid_atom.reply().map_err(failed)?.atom;
        let resources = resources.reply().map_err(failed)?;
        let primary = primary.reply().map_err(failed)?.output;
        let timestamp = resources.config_timestamp;

        let output_cookies = resources
            .outputs
            .iter()
            .map(|&output| {
                let info = conn.randr_get_output_info(output, timestamp)?;
                let edid = (edid_atom != u32::from(xproto::AtomEnum::NONE))
                    .then(|| {
                        conn.randr_get_output_property(
                            output,
                            edid_atom,
                            xproto::AtomEnum::ANY,
                            0,
                            EDID_LENGTH,
                            false,
                            false,
                        )
                    })
                    .transpose()?;
                Ok((output, info, edid))
            })
            .collect::<Result<Vec<_>, ConnectionError>>()
            .map_err(lost)?;
        let crtc_cookies = resources
            .crtcs
            .iter()
            .map(|&crtc| {
                Ok((
                    crtc,
                    conn.randr_get_crtc_info(crtc, timestamp)?,
                    conn.randr_get_crtc_transform(crtc)?,
                ))
            })
            .collect::<Result<Vec<_>, ConnectionError>>()
            .map_err(lost)?;

        let mut outputs = Vec::with_capacity(output_cookies.len());
        for (id, info, edid) in output_cookies {
            let info = match info.reply() {
                Ok(info) => info,
                Err(error) => return changed_or_failed(error),
            };
            if let Some(read) = stale(info.status) {
                return Ok(read);
            }
            let edid = match edid.map(|cookie| cookie.reply()).transpose() {
                Ok(edid) => edid,
                Err(error) => return changed_or_failed(error),
            };
            outputs.push(OutputInfo {
                id,
                name: info.name,
                connection: info.connection.into(),
                crtc: info.crtc,
                modes: info.modes,
                num_preferred: info.num_preferred,
                edid: edid
                    .filter(|property| property.type_ != u32::from(xproto::AtomEnum::NONE))
                    .map(|property| Property {
                        type_atom: property.type_,
                        format: property.format,
                        data: property.data,
                    }),
            });
        }

        let mut crtcs = Vec::with_capacity(crtc_cookies.len());
        for (id, info, transform) in crtc_cookies {
            let info = match info.reply() {
                Ok(info) => info,
                Err(error) => return changed_or_failed(error),
            };
            if let Some(read) = stale(info.status) {
                return Ok(read);
            }
            let transform = match transform.reply() {
                Ok(transform) => transform.current_transform,
                Err(error) => return changed_or_failed(error),
            };
            crtcs.push(CrtcInfo {
                id,
                x: info.x,
                y: info.y,
                mode: info.mode,
                rotation: info.rotation.into(),
                transform: [
                    transform.matrix11,
                    transform.matrix12,
                    transform.matrix13,
                    transform.matrix21,
                    transform.matrix22,
                    transform.matrix23,
                    transform.matrix31,
                    transform.matrix32,
                    transform.matrix33,
                ],
            });
        }

        let modes = resources
            .modes
            .iter()
            .map(|mode| ModeInfo {
                id: mode.id,
                width: mode.width,
                height: mode.height,
                dot_clock: mode.dot_clock,
                htotal: mode.htotal,
                vtotal: mode.vtotal,
                flags: mode.mode_flags.into(),
            })
            .collect();

        Ok(Read::Done(RandrState {
            outputs,
            crtcs,
            modes,
            primary,
        }))
    }
}

/// The outcome of one pass over the RandR state.
enum Read {
    Done(RandrState),
    /// The configuration changed under the pass; the reason, should no pass succeed.
    Changed(String),
}

/// A reply status that says the configuration changed since the screen resources were
/// read, or that the server could not answer.
fn stale(status: randr::SetConfig) -> Option<Read> {
    (status != randr::SetConfig::SUCCESS)
        .then(|| Read::Changed(format!("reply status {}", u8::from(status))))
}

/// An X11 error for an output or CRTC id usually means it went away (a dock unplugged
/// mid-query): read again. A lost connection ends the query.
fn changed_or_failed(error: ReplyError) -> Result<Read, BackendError> {
    match error {
        ReplyError::ConnectionError(error) => Err(lost(error)),
        ReplyError::X11Error(error) => Ok(Read::Changed(format!("{:?}", error.error_kind))),
    }
}

fn lost(error: ConnectionError) -> BackendError {
    BackendError::ConnectionLost(error.to_string())
}

fn failed(error: ReplyError) -> BackendError {
    match error {
        ReplyError::ConnectionError(error) => lost(error),
        ReplyError::X11Error(error) => {
            BackendError::Request(format!("X11 error {:?}", error.error_kind))
        }
    }
}

impl DisplayBackend for X11Backend {
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        self.guard(|| {
            translate::outputs(&self.read_state()?)
                .map_err(|error| BackendError::Request(error.to_string()))
        })
    }

    /// Not implemented yet: refuses every layout before sending anything.
    fn apply(&mut self, _layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.guard(|| Ok(()))?;
        Err(ApplyError::Rejected {
            output: None,
            reason: "applying layouts through RandR is not implemented yet".into(),
        })
    }

    /// Not implemented yet: always fails.
    fn subscribe(&self) -> Result<EventReceiver, BackendError> {
        self.guard(|| {
            Err(BackendError::Request(
                "RandR change events are not implemented yet".into(),
            ))
        })
    }
}
