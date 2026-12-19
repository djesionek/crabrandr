//! [`X11Backend`]: reads the RandR state of a screen over an X11 connection.
//!
//! Requests go out through `x11rb`, in Rust; neither the `xrandr` binary nor a C library
//! is involved. The replies are copied into a [`RandrState`] and handed to
//! [`translate`](crate::translate), so everything past the wire is testable without a
//! server.
//!
//! A query reports what the server knows already: it reads the current screen resources
//! (`RRGetScreenResourcesCurrent`), which does not make the server re-probe its outputs.
//! Probing is slow and can make screens flicker; a monitor the driver has not noticed yet
//! shows up once the server reports it, which also sends a change event.
//!
//! [`subscribe`](DisplayBackend::subscribe) opens a second connection to the same display
//! and hands it to the [`subscription`] thread.

use std::sync::OnceLock;

use crabrandr_core::backend::{ApplyError, BackendError, DisplayBackend, EventReceiver};
use crabrandr_core::model::{Output, ResolvedLayout};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::errors::{ConnectError, ConnectionError, ReplyError};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use crate::state::{CrtcInfo, ModeInfo, OutputInfo, Property, RandrState, ScreenInfo};
use crate::{subscription, translate};

/// The oldest RandR version that has everything a query reads: the current screen
/// resources without a re-probe, the primary output and CRTC transforms (RandR 1.3).
///
/// It is also the version the backend announces. A server hides non-desktop outputs, such
/// as VR headsets, from clients older than RandR 1.6 by reporting them disconnected, so
/// they never end up in a desktop layout.
const MIN_VERSION: (u32, u32) = (1, 3);

/// How often a query reads the state before it gives up on the configuration settling.
pub(crate) const ATTEMPTS: usize = 4;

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
/// [`query`](DisplayBackend::query) and [`subscribe`](DisplayBackend::subscribe) are
/// implemented. [`apply`](DisplayBackend::apply) is not yet: it refuses every layout with
/// [`ApplyError::Rejected`] before sending anything, and the error says so.
pub struct X11Backend {
    pub(crate) connection: RustConnection,
    pub(crate) root: xproto::Window,
    /// The index of the root's screen in the connection setup.
    screen: usize,
    /// The display connected to, so a subscription can open its own connection to it.
    display: Option<String>,
    /// Set by the first call that loses the connection; every later call returns it.
    lost: OnceLock<BackendError>,
}

impl X11Backend {
    /// Connects to `display`, or to `$DISPLAY` when `None`, and checks that the server
    /// offers RandR 1.3 or later.
    pub fn connect(display: Option<&str>) -> Result<Self, X11ConnectError> {
        let display = display
            .map(str::to_owned)
            .or_else(|| std::env::var("DISPLAY").ok());
        let (connection, screen) = x11rb::connect(display.as_deref())?;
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
            screen,
            display,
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

    /// The raw RandR state, as one consistent pass read it, without translating it.
    ///
    /// Reads again when the configuration changed under the pass, like
    /// [`query`](DisplayBackend::query). For bug reports and test fixtures.
    pub fn read_raw_state(&self) -> Result<RandrState, BackendError> {
        self.guard(|| {
            let mut reason = String::new();
            for _ in 0..ATTEMPTS {
                match self.read_state()? {
                    Read::Done(state) => return Ok(state),
                    Read::Changed(why) => reason = why,
                }
            }
            Err(BackendError::Request(format!(
                "the configuration kept changing while it was read: {reason}"
            )))
        })
    }

    /// The screen's current size in pixels and millimetres and the range it may take, for a
    /// dump. The millimetres are the ones the connection setup reported (no RandR request
    /// returns the current ones), so they can be stale after a size change.
    pub fn read_screen_info(&self) -> Result<ScreenInfo, BackendError> {
        self.guard(|| {
            let conn = &self.connection;
            let geometry = conn.get_geometry(self.root).map_err(lost)?;
            let range = conn.randr_get_screen_size_range(self.root).map_err(lost)?;
            let geometry = geometry.reply().map_err(failed)?;
            let range = range.reply().map_err(failed)?;
            let root = &conn.setup().roots[self.screen];
            Ok(ScreenInfo {
                width: geometry.width,
                height: geometry.height,
                width_mm: root.width_in_millimeters.into(),
                height_mm: root.height_in_millimeters.into(),
                min_width: range.min_width,
                min_height: range.min_height,
                max_width: range.max_width,
                max_height: range.max_height,
            })
        })
    }

    /// One pass: the screen resources, everything they list, and the screen resources once
    /// more to see that nothing changed in between. Within a step the requests are
    /// pipelined.
    pub(crate) fn read_state(&self) -> Result<Read, BackendError> {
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
        // The server answers in order, so this reply comes after every one above.
        let resources_after = conn
            .randr_get_screen_resources_current(self.root)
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
                crtcs: info.crtcs,
                clones: info.clones,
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
            let (transform, transforms) = match transform.reply() {
                Ok(transform) => (transform.current_transform, transform.has_transforms),
                Err(error) => return changed_or_failed(error),
            };
            crtcs.push(CrtcInfo {
                id,
                x: info.x,
                y: info.y,
                width: info.width,
                height: info.height,
                mode: info.mode,
                rotation: info.rotation.into(),
                rotations: info.rotations.into(),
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
                transforms,
            });
        }

        let resources_after = resources_after.reply().map_err(failed)?;
        let modes = mode_infos(&resources);
        if resources_after.config_timestamp != resources.config_timestamp
            || resources_after.timestamp != resources.timestamp
            || resources_after.outputs != resources.outputs
            || resources_after.crtcs != resources.crtcs
            || mode_infos(&resources_after) != modes
        {
            return Ok(Read::Changed("the screen resources changed".into()));
        }

        Ok(Read::Done(RandrState {
            outputs,
            crtcs,
            modes,
            primary,
        }))
    }
}

fn mode_infos(resources: &randr::GetScreenResourcesCurrentReply) -> Vec<ModeInfo> {
    resources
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
        .collect()
}

/// Reads the state with `read` and translates it, reading again when the configuration
/// changed while it was read.
///
/// A state that does not translate (an output naming a mode the screen resources lack) is
/// taken for a change in between too: Xorg ignores the config timestamp of output and CRTC
/// requests, so a monitor plugged in mid-query can leave such a state. After [`ATTEMPTS`]
/// reads the last reason is the error. Errors from `read` itself end the query at once.
fn read_outputs(
    mut read: impl FnMut() -> Result<Read, BackendError>,
) -> Result<Vec<Output>, BackendError> {
    let mut attempt = 1;
    loop {
        let error = match read()? {
            Read::Done(state) => match translate::outputs(&state) {
                Ok(outputs) => return Ok(outputs),
                Err(error) => BackendError::Request(error.to_string()),
            },
            Read::Changed(reason) => BackendError::Request(format!(
                "the configuration kept changing while it was read: {reason}"
            )),
        };
        if attempt == ATTEMPTS {
            return Err(error);
        }
        attempt += 1;
    }
}

/// The outcome of one pass over the RandR state.
pub(crate) enum Read {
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

pub(crate) fn lost(error: ConnectionError) -> BackendError {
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
    /// Reads what the server knows now, without making it re-probe its outputs.
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        self.guard(|| read_outputs(|| self.read_state()))
    }

    /// Not implemented yet: refuses every layout before sending anything.
    fn apply(&mut self, _layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.guard(|| Ok(()))?;
        Err(ApplyError::Rejected {
            output: None,
            reason: "applying layouts through RandR is not implemented yet".into(),
        })
    }

    /// Opens a second connection to the same display and reads RandR notifications from it
    /// on a new thread; [`events`](crate::events) says what each one is reported as.
    ///
    /// Failing to set the subscription up is a [`BackendError::Request`]: it says nothing
    /// about this backend's own connection.
    fn subscribe(&self) -> Result<EventReceiver, BackendError> {
        self.guard(|| Ok(()))?;
        let backend = Self::connect(self.display.as_deref()).map_err(|error| {
            BackendError::Request(format!("cannot connect for change events: {error}"))
        })?;
        subscription::start(backend).map_err(|error| match error {
            BackendError::ConnectionLost(reason) => BackendError::Request(format!(
                "lost the connection for change events while setting it up: {reason}"
            )),
            error => error,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// One connected output showing mode 1, or naming mode 2 too when `dangling`, as a
    /// monitor plugged in mid-query can leave it.
    fn state(dangling: bool) -> RandrState {
        RandrState {
            outputs: vec![OutputInfo {
                id: 1,
                name: b"DP-1".to_vec(),
                connection: 0,
                crtc: 0,
                modes: if dangling { vec![1, 2] } else { vec![1] },
                num_preferred: 1,
                crtcs: vec![],
                clones: vec![],
                edid: None,
            }],
            crtcs: vec![],
            modes: vec![ModeInfo {
                id: 1,
                width: 1920,
                height: 1080,
                dot_clock: 148_500_000,
                htotal: 2200,
                vtotal: 1125,
                flags: 0,
            }],
            primary: 0,
        }
    }

    /// Plays `reads` in order and counts the calls.
    fn scripted(
        reads: Vec<Result<Read, BackendError>>,
        calls: &Cell<usize>,
    ) -> impl FnMut() -> Result<Read, BackendError> {
        let mut reads = reads.into_iter();
        move || {
            calls.set(calls.get() + 1);
            reads.next().expect("read once too often")
        }
    }

    #[test]
    fn untranslatable_state_is_read_again() {
        let calls = Cell::new(0);
        let read = scripted(
            vec![Ok(Read::Done(state(true))), Ok(Read::Done(state(false)))],
            &calls,
        );
        let outputs = read_outputs(read).unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(outputs[0].modes.len(), 1);
    }

    #[test]
    fn changed_resources_are_read_again() {
        let calls = Cell::new(0);
        let read = scripted(
            vec![
                Ok(Read::Changed("the screen resources changed".into())),
                Ok(Read::Done(state(false))),
            ],
            &calls,
        );
        assert!(read_outputs(read).is_ok());
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn translation_error_is_reported_after_the_last_attempt() {
        let calls = Cell::new(0);
        let reads = (0..ATTEMPTS).map(|_| Ok(Read::Done(state(true)))).collect();
        let error = read_outputs(scripted(reads, &calls)).unwrap_err();
        assert_eq!(calls.get(), ATTEMPTS);
        assert_eq!(
            error,
            BackendError::Request(
                "output DP-1 refers to mode 2, which the screen does not list".into()
            )
        );
    }

    #[test]
    fn a_configuration_that_keeps_changing_is_an_error() {
        let calls = Cell::new(0);
        let reads = (0..ATTEMPTS)
            .map(|_| Ok(Read::Changed("reply status 1".into())))
            .collect();
        let error = read_outputs(scripted(reads, &calls)).unwrap_err();
        assert_eq!(calls.get(), ATTEMPTS);
        assert!(
            matches!(&error, BackendError::Request(reason) if reason.contains("kept changing")),
            "{error}"
        );
    }

    #[test]
    fn a_lost_connection_is_not_retried() {
        let calls = Cell::new(0);
        let lost = BackendError::ConnectionLost("broken pipe".into());
        let read = scripted(vec![Err(lost.clone())], &calls);
        assert_eq!(read_outputs(read), Err(lost));
        assert_eq!(calls.get(), 1);
    }
}
