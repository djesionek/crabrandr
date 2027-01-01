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
//!
//! An apply checks the layout ([`ResolvedLayout::validate`]), grabs the server, reads the
//! state and the screen, [plans](crate::plan) the requests and [executes](crate::exec)
//! them, rolling back on a refusal, then lets the server go. Until the first request
//! nothing changes: every error up to there means the screen is as it was. When the driver
//! could not carry out a configure, or the server refused the screen size, all of this is
//! done once more on another [route](crate::route).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::OnceLock;

use crabrandr_core::backend::{ApplyError, BackendError, DisplayBackend, EventReceiver};
use crabrandr_core::identity::parse_edid;
use crabrandr_core::model::{Capabilities, ConnectorName, Edid, Output, ResolvedLayout};
use x11rb::CURRENT_TIME;
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::cookie::Cookie;
use x11rb::errors::{ConnectError, ConnectionError, ReplyError};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::render;
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use crate::exec::{SendError, Sender};
use crate::plan::{PlannedRequest, Request};
use crate::route::{Route, by_routes};
use crate::shown::{Panning, Shown};
use crate::size_check::SizeCheck;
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
    #[error(
        "cannot connect to the X server: the display {0:?} is a socket path, which is \
         not supported; name it by number, like \":1\""
    )]
    SocketPath(String),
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
/// Implements [`query`](DisplayBackend::query), [`apply`](DisplayBackend::apply) and
/// [`subscribe`](DisplayBackend::subscribe).
pub struct X11Backend {
    pub(crate) connection: RustConnection,
    pub(crate) root: xproto::Window,
    /// The index of the root's screen in the connection setup.
    screen: usize,
    /// The display connected to, so a subscription, or a fresh read of the physical size,
    /// can open its own connection to it.
    display: Option<String>,
    /// The screen's physical size, if known to be current; see [`Physical`].
    physical: Option<Physical>,
    /// How the server checks a new screen size: by its vendor and release, and by what a
    /// refusal told since. It is as good as the connection, which has one server.
    size_check: Cell<SizeCheck>,
    /// Set by the first call that loses the connection; every later call returns it.
    lost: OnceLock<BackendError>,
}

/// The screen's size in pixels and millimetres.
///
/// No RandR request reports the physical size without making the server re-probe its
/// outputs, so it comes from the connection setup, which shows the screen as it was when
/// the connection was made, and from the size each apply sets. It is current while the
/// screen still has its pixel size: a size another client set since is noticed by the
/// pixel size and read again from the setup of a new connection. (A client that changes
/// the physical size alone, or changes the size and back, goes unnoticed.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Physical {
    width: u16,
    height: u16,
    width_mm: u32,
    height_mm: u32,
}

impl Physical {
    fn of(screen: &xproto::Screen) -> Self {
        Self {
            width: screen.width_in_pixels,
            height: screen.height_in_pixels,
            width_mm: screen.width_in_millimeters.into(),
            height_mm: screen.height_in_millimeters.into(),
        }
    }
}

/// What the connection setup tells of how the server checks a screen size.
fn size_check_of(connection: &RustConnection) -> SizeCheck {
    let setup = connection.setup();
    SizeCheck::of(&setup.vendor, setup.release_number)
}

impl X11Backend {
    /// Connects to `display`, or to `$DISPLAY` when `None`, and checks that the server
    /// offers RandR 1.3 or later.
    pub fn connect(display: Option<&str>) -> Result<Self, X11ConnectError> {
        let display = display
            .map(str::to_owned)
            .or_else(|| std::env::var("DISPLAY").ok());
        let (connection, screen) = crate::connect(display.as_deref())?;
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
        let physical = Physical::of(&connection.setup().roots[screen]);
        let size_check = Cell::new(size_check_of(&connection));
        Ok(Self {
            connection,
            root,
            screen,
            display,
            physical: Some(physical),
            size_check,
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
        self.guard(|| self.read_settled().map(|(state, _)| state))
    }

    /// The state and the config timestamp of its screen resources, read again while the
    /// configuration changes under a pass.
    fn read_settled(&self) -> Result<(RandrState, xproto::Timestamp), BackendError> {
        let mut reason = String::new();
        for _ in 0..ATTEMPTS {
            match self.read_state()? {
                Read::Done(state, timestamp) => return Ok((state, timestamp)),
                Read::Changed(why) => reason = why,
            }
        }
        Err(BackendError::Request(format!(
            "the configuration kept changing while it was read: {reason}"
        )))
    }

    /// Applies an already validated `layout`; see [`DisplayBackend::apply`].
    ///
    /// Takes the direct route, then another if need be; see [`route`](crate::route).
    fn apply_validated(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        by_routes(|route| self.apply_on(route, layout))
    }

    /// Applies `layout` on `route`.
    ///
    /// Grabs the server for the whole sequence, rollback included, so no other client sees
    /// the steps in between or changes the configuration among them. The physical size is
    /// read again first when it is stale, which takes a new connection: one cannot be made
    /// while the server is grabbed.
    fn apply_on(&mut self, route: Route, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        for _ in 0..ATTEMPTS {
            let physical = match self.physical {
                Some(physical) => physical,
                None => self.read_physical()?,
            };
            self.physical = Some(physical);
            let outcome = under_grab(&self.connection, &self.lost, || {
                self.apply_grabbed(route, layout, physical)
            })?;
            match outcome {
                Grabbed::Stale => self.physical = None,
                Grabbed::Done(result, physical) => {
                    self.physical = physical;
                    return result;
                }
            }
        }
        Err(BackendError::Request(
            "the screen kept changing size while the layout was applied".into(),
        )
        .into())
    }

    /// Reads the physical size from the setup of a new connection.
    fn read_physical(&self) -> Result<Physical, BackendError> {
        let (connection, _) = crate::connect(self.display.as_deref())
            .map_err(|error| BackendError::Request(format!("cannot reconnect: {error}")))?;
        connection
            .setup()
            .roots
            .get(self.screen)
            .map(Physical::of)
            .ok_or_else(|| BackendError::Request("the screen is gone".into()))
    }

    /// Reads, plans and executes while the server is grabbed, assuming `physical`.
    fn apply_grabbed(&self, route: Route, layout: &ResolvedLayout, physical: Physical) -> Grabbed {
        let (state, config_timestamp, screen) = match self.read_for_apply(physical) {
            Ok(Some(read)) => read,
            Ok(None) => return Grabbed::Stale,
            Err(error) => return Grabbed::Done(Err(error.into()), Some(physical)),
        };
        let requests = match route.plan(&state, &screen, layout, self.size_check.get()) {
            Ok(requests) => requests,
            Err(error) => return Grabbed::Done(Err(error.into()), Some(physical)),
        };
        let mut sender = X11Sender::new(self, config_timestamp);
        let result = route.execute(&mut sender, &state, &screen, &requests);
        // A connection lost while rolling back is reported as `RollbackFailed`, to keep
        // the failed step; the backend is finished all the same.
        if let Some(reason) = sender.lost {
            let _ = self.lost.set(BackendError::ConnectionLost(reason));
        }
        let physical = match &result {
            Ok(()) => Some(size_after(&requests).unwrap_or(physical)),
            // Rolled back, or refused before anything changed.
            Err(ApplyError::StepFailed { .. } | ApplyError::Backend(BackendError::Request(_))) => {
                Some(physical)
            }
            Err(_) => None,
        };
        Grabbed::Done(result, physical)
    }

    /// The state, its config timestamp and the screen, or `None` when the screen no longer
    /// has the pixel size `physical` belongs to.
    fn read_for_apply(
        &self,
        physical: Physical,
    ) -> Result<Option<(RandrState, xproto::Timestamp, ScreenInfo)>, BackendError> {
        let screen = self.read_screen_info()?;
        if (screen.width, screen.height) != (physical.width, physical.height) {
            return Ok(None);
        }
        let (state, timestamp) = self.read_settled()?;
        let screen = ScreenInfo {
            width_mm: physical.width_mm,
            height_mm: physical.height_mm,
            ..screen
        };
        Ok(Some((state, timestamp, screen)))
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

    /// Asks for the `EDID` property of `output`.
    fn request_edid(
        &self,
        output: randr::Output,
        edid_atom: xproto::Atom,
    ) -> Result<Cookie<'_, RustConnection, randr::GetOutputPropertyReply>, ConnectionError> {
        self.connection.randr_get_output_property(
            output,
            edid_atom,
            xproto::AtomEnum::ANY,
            0,
            EDID_LENGTH,
            false,
            false,
        )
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
                    .then(|| self.request_edid(output, edid_atom))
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
        let mut resources_after = conn
            .randr_get_screen_resources_current(self.root)
            .map_err(lost)?;

        let mut reread = false;
        let mut outputs = Vec::with_capacity(output_cookies.len());
        for (id, info, edid) in output_cookies {
            let info = match info.reply() {
                Ok(info) => info,
                Err(error) => return changed_or_failed(error),
            };
            if let Some(read) = stale(info.status) {
                return Ok(read);
            }
            let mut edid = match edid.map(|cookie| cookie.reply()).transpose() {
                Ok(edid) => edid,
                Err(error) => return changed_or_failed(error),
            };
            // R-PROF-1: read an EDID with a bad checksum once more. The X server answers
            // from the property it holds, so this differs only if it has probed the
            // output again in between. What the second read gives counts, bad or not.
            if edid.as_ref().is_some_and(bad_checksum) {
                reread = true;
                edid = match self.request_edid(id, edid_atom).map_err(lost)?.reply() {
                    Ok(edid) => Some(edid),
                    Err(error) => return changed_or_failed(error),
                };
            }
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
            let transform = match transform.reply() {
                Ok(transform) => transform,
                Err(error) => return changed_or_failed(error),
            };
            let current = transform.current_transform;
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
                    current.matrix11,
                    current.matrix12,
                    current.matrix13,
                    current.matrix21,
                    current.matrix22,
                    current.matrix23,
                    current.matrix31,
                    current.matrix32,
                    current.matrix33,
                ],
                filter: transform.current_filter_name,
                filter_params: transform.current_params,
                transforms: transform.has_transforms,
            });
        }

        // The check for a change has to come after everything it covers.
        if reread {
            resources_after = conn
                .randr_get_screen_resources_current(self.root)
                .map_err(lost)?;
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

        Ok(Read::Done(
            RandrState {
                outputs,
                crtcs,
                modes,
                primary,
            },
            timestamp,
        ))
    }
}

/// How an apply under the server grab ended.
enum Grabbed {
    /// The screen's pixel size is not the one the physical size belongs to.
    Stale,
    /// The result, and the physical size afterwards if it is known.
    Done(Result<(), ApplyError>, Option<Physical>),
}

/// What [`ServerGrab`] needs of a connection.
trait Grab {
    fn grab(&self) -> Result<(), ConnectionError>;
    /// Ends the grab and flushes, so the server sees it at once.
    fn ungrab(&self) -> Result<(), ConnectionError>;
}

impl Grab for RustConnection {
    fn grab(&self) -> Result<(), ConnectionError> {
        self.grab_server()?;
        Ok(())
    }

    fn ungrab(&self) -> Result<(), ConnectionError> {
        self.ungrab_server()?;
        self.flush()
    }
}

/// The server grab, held while it lives: dropping it ends the grab on every path, a panic
/// included, so a backend that outlives a caught panic does not leave every other client
/// of the X server frozen.
struct ServerGrab<'a, C: Grab> {
    connection: &'a C,
    released: bool,
}

impl<'a, C: Grab> ServerGrab<'a, C> {
    fn new(connection: &'a C) -> Result<Self, BackendError> {
        connection.grab().map_err(lost)?;
        Ok(Self {
            connection,
            released: false,
        })
    }

    /// Ends the grab, reporting a lost connection.
    fn release(mut self) -> Result<(), BackendError> {
        self.released = true;
        self.connection.ungrab().map_err(lost)
    }
}

impl<C: Grab> Drop for ServerGrab<'_, C> {
    fn drop(&mut self) {
        if !self.released {
            // Nothing to report to: the connection is lost if this fails.
            let _ = self.connection.ungrab();
        }
    }
}

/// Runs `work` under the server grab of `connection`, then ends the grab.
///
/// When `work` failed, its error is the result even if ending the grab fails too: it names
/// the failed step and output, which a bare lost connection would not. A connection lost
/// on the way is recorded in `lost` either way, so the backend is finished afterwards.
/// Ending the grab fails the call only when `work` succeeded or found the screen stale.
fn under_grab<C: Grab>(
    connection: &C,
    lost: &OnceLock<BackendError>,
    work: impl FnOnce() -> Grabbed,
) -> Result<Grabbed, ApplyError> {
    let grab = ServerGrab::new(connection)?;
    let outcome = work();
    let released = grab.release();
    if let Err(error @ BackendError::ConnectionLost(_)) = &released {
        let _ = lost.set(error.clone());
    }
    match (outcome, released) {
        (outcome @ Grabbed::Done(Err(_), _), _) => Ok(outcome),
        (_, Err(error)) => Err(error.into()),
        (outcome, Ok(())) => Ok(outcome),
    }
}

/// Sends plan requests over the backend's connection, waiting for each answer.
struct X11Sender<'a> {
    backend: &'a X11Backend,
    /// The config timestamp of the screen resources the plan was made from.
    config_timestamp: xproto::Timestamp,
    /// Why the connection was lost, once a request found it lost.
    lost: Option<String>,
}

impl<'a> X11Sender<'a> {
    fn new(backend: &'a X11Backend, config_timestamp: xproto::Timestamp) -> Self {
        Self {
            backend,
            config_timestamp,
            lost: None,
        }
    }

    fn send_request(&self, request: &Request) -> Result<(), SendError> {
        let conn = &self.backend.connection;
        let root = self.backend.root;
        let lost = |error: ConnectionError| SendError::ConnectionLost(error.to_string());
        match request {
            Request::SetCrtcConfig(config) => {
                let reply = conn
                    .randr_set_crtc_config(
                        config.crtc,
                        CURRENT_TIME,
                        self.config_timestamp,
                        config.x,
                        config.y,
                        config.mode,
                        randr::Rotation::from(config.rotation),
                        &config.outputs,
                    )
                    .map_err(lost)?
                    .reply()
                    .map_err(refused)?;
                answered(reply.status)
            }
            Request::SetCrtcTransform {
                crtc,
                transform,
                filter,
            } => {
                let [m11, m12, m13, m21, m22, m23, m31, m32, m33] = *transform;
                let transform = render::Transform {
                    matrix11: m11,
                    matrix12: m12,
                    matrix13: m13,
                    matrix21: m21,
                    matrix22: m22,
                    matrix23: m23,
                    matrix31: m31,
                    matrix32: m32,
                    matrix33: m33,
                };
                conn.randr_set_crtc_transform(*crtc, transform, &filter.name, &filter.params)
                    .map_err(lost)?
                    .check()
                    .map_err(refused)
            }
            &Request::SetScreenSize {
                width,
                height,
                width_mm,
                height_mm,
            } => conn
                .randr_set_screen_size(root, width, height, width_mm, height_mm)
                .map_err(lost)?
                .check()
                .map_err(refused),
            &Request::SetOutputPrimary { output } => conn
                .randr_set_output_primary(root, output)
                .map_err(lost)?
                .check()
                .map_err(refused),
        }
    }
}

impl Sender for X11Sender<'_> {
    fn send(&mut self, request: &Request) -> Result<(), SendError> {
        let result = self.send_request(request);
        if let Err(SendError::ConnectionLost(reason)) = &result {
            self.lost.get_or_insert_with(|| reason.clone());
        }
        result
    }

    /// A connection lost here is noticed by the next request.
    fn read_back(&mut self) -> Option<Shown> {
        let Ok(Read::Done(state, _)) = self.backend.read_state() else {
            return None;
        };
        let conn = &self.backend.connection;
        let panning = state
            .crtcs
            .iter()
            .filter(|crtc| crtc.mode != 0)
            .filter_map(|crtc| {
                // A driver without panning answers with an error or an empty area.
                let area = conn.randr_get_panning(crtc.id).ok()?.reply().ok()?;
                (area.width != 0 || area.height != 0).then_some(Panning {
                    crtc: crtc.id,
                    left: area.left,
                    top: area.top,
                    width: area.width,
                    height: area.height,
                })
            })
            .collect();
        Some(Shown { state, panning })
    }

    fn size_check(&self) -> SizeCheck {
        self.backend.size_check.get()
    }

    fn counts_twice(&mut self) {
        self.backend.size_check.set(SizeCheck::CountsTwice);
    }
}

/// The screen size `requests` leave, if they set one: the last, as the gentle route can set two.
fn size_after(requests: &[PlannedRequest]) -> Option<Physical> {
    requests
        .iter()
        .rev()
        .find_map(|planned| match planned.request {
            Request::SetScreenSize {
                width,
                height,
                width_mm,
                height_mm,
            } => Some(Physical {
                width,
                height,
                width_mm,
                height_mm,
            }),
            _ => None,
        })
}

/// What the status of an `RRSetCrtcConfig` reply says. Only `FAILED` is the driver's.
fn answered(status: randr::SetConfig) -> Result<(), SendError> {
    match status {
        randr::SetConfig::SUCCESS => Ok(()),
        randr::SetConfig::FAILED => Err(SendError::Failed),
        status => Err(SendError::Refused(format!(
            "the server answered {status:?}"
        ))),
    }
}

/// An X11 error refuses the request; a connection error loses the connection.
fn refused(error: ReplyError) -> SendError {
    match error {
        ReplyError::ConnectionError(error) => SendError::ConnectionLost(error.to_string()),
        ReplyError::X11Error(error) => {
            SendError::Refused(format!("X11 error {:?}", error.error_kind))
        }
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
            Read::Done(state, _) => match translate::outputs(&state) {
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

/// Whether the property holds an EDID that is readable but has a bad base-block checksum.
fn bad_checksum(property: &randr::GetOutputPropertyReply) -> bool {
    property.format == 8
        && parse_edid(&Edid::new(property.data.clone())).is_ok_and(|info| !info.checksum_ok)
}

/// The outcome of one pass over the RandR state.
pub(crate) enum Read {
    /// The state, and the config timestamp of the screen resources it was read from.
    Done(RandrState, xproto::Timestamp),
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
    fn capabilities(&self) -> Result<BTreeMap<ConnectorName, Capabilities>, BackendError> {
        Ok(translate::capabilities(&self.read_raw_state()?))
    }

    /// Reads what the server knows now, without making it re-probe its outputs.
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        self.guard(|| read_outputs(|| self.read_state()))
    }

    /// Validates `layout`, then plans and executes it under a server grab (R-X11-2,
    /// R-X11-3); see the module docs of [`exec`](crate::exec) for what each error means.
    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.guard(|| Ok(()))?;
        layout.validate()?;
        let result = self.apply_validated(layout);
        if let Err(ApplyError::Backend(error @ BackendError::ConnectionLost(_))) = &result {
            let _ = self.lost.set(error.clone());
        }
        result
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

    use crabrandr_core::backend::ApplyStep;

    use super::*;
    use crate::{exec, plan};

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

    #[test]
    fn only_the_status_failed_is_the_drivers_failure() {
        assert_eq!(answered(randr::SetConfig::SUCCESS), Ok(()));
        assert_eq!(answered(randr::SetConfig::FAILED), Err(SendError::Failed));
        for status in [
            randr::SetConfig::INVALID_CONFIG_TIME,
            randr::SetConfig::INVALID_TIME,
        ] {
            assert!(matches!(answered(status), Err(SendError::Refused(_))));
        }
    }

    #[test]
    fn the_last_screen_size_of_a_plan_is_the_one_it_leaves() {
        let size = |width, height| PlannedRequest {
            step: ApplyStep::ScreenSize,
            output: None,
            request: Request::SetScreenSize {
                width,
                height,
                width_mm: 500,
                height_mm: 300,
            },
        };
        let after = size_after(&[size(1920, 1920), size(1080, 1920)]).unwrap();
        assert_eq!((after.width, after.height), (1080, 1920));
        assert_eq!(size_after(&[]), None);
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

    mod scripted_server {
        use std::io::{Read as _, Write as _};
        use std::os::unix::net::UnixStream;
        use std::thread::JoinHandle;

        use x11rb::rust_connection::DefaultStream;
        use x11rb::x11_utils::Serialize;

        use super::*;

        const RANDR: u8 = 140;
        const INTERN_ATOM: u8 = 16;
        const QUERY_EXTENSION: u8 = 98;
        const RESOURCES: u8 = 25;
        const PRIMARY: u8 = 31;
        const OUTPUT_INFO: u8 = 9;
        const OUTPUT_PROPERTY: u8 = 15;

        /// An EDID base block with a valid header, manufacturer and checksum.
        fn good() -> Vec<u8> {
            let mut edid = vec![0u8; 128];
            edid[1..7].fill(0xff);
            edid[8..10].copy_from_slice(&[0x10, 0xac]);
            edid[127] = edid[..127]
                .iter()
                .fold(0u8, |sum, byte| sum.wrapping_sub(*byte));
            edid
        }

        /// [`good`] with one byte of the serial number flipped, `which` telling two apart.
        fn bad(which: u8) -> Vec<u8> {
            let mut edid = good();
            edid[12] ^= which;
            edid
        }

        /// A reply's bytes as the server sends them.
        fn reply(body: impl Into<Vec<u8>>, sequence: u16) -> Vec<u8> {
            let mut bytes = body.into();
            bytes.resize(bytes.len().max(32).next_multiple_of(4), 0);
            bytes[0] = 1;
            bytes[2..4].copy_from_slice(&sequence.to_ne_bytes());
            let length = u32::try_from((bytes.len() - 32) / 4).unwrap();
            bytes[4..8].copy_from_slice(&length.to_ne_bytes());
            bytes
        }

        /// Serves one client with one output and no CRTC; the `n`th read of its EDID
        /// gives `edids[n]`, and one read more is a failure. Returns the requests.
        fn serve(mut stream: UnixStream, edids: Vec<Vec<u8>>) -> Vec<u8> {
            let mut setup_request = [0; 12];
            stream.read_exact(&mut setup_request).unwrap();
            let mut setup: Vec<u8> = xproto::Setup {
                status: 1,
                protocol_major_version: 11,
                resource_id_mask: 0x001f_ffff,
                maximum_request_length: u16::MAX,
                // A release after the last one known to count positions twice.
                release_number: 12_601_001,
                vendor: b"The X.Org Foundation".to_vec(),
                roots: vec![xproto::Screen {
                    root: 1,
                    ..xproto::Screen::default()
                }],
                ..xproto::Setup::default()
            }
            .serialize();
            let length = u16::try_from((setup.len() - 8) / 4).unwrap();
            setup[6..8].copy_from_slice(&length.to_ne_bytes());
            stream.write_all(&setup).unwrap();

            let mut edids = edids.into_iter();
            let mut requests = Vec::new();
            let mut sequence = 0u16;
            let mut header = [0; 4];
            // Until the client hangs up.
            while stream.read_exact(&mut header).is_ok() {
                let words = u16::from_ne_bytes([header[2], header[3]]);
                let mut rest = vec![0; usize::from(words) * 4 - 4];
                stream.read_exact(&mut rest).unwrap();
                sequence += 1;
                let request = if header[0] == RANDR {
                    header[1]
                } else {
                    header[0]
                };
                requests.push(request);
                let body: Vec<u8> = match request {
                    INTERN_ATOM => xproto::InternAtomReply {
                        atom: 100,
                        ..Default::default()
                    }
                    .serialize()
                    .into(),
                    QUERY_EXTENSION => xproto::QueryExtensionReply {
                        present: true,
                        major_opcode: RANDR,
                        ..Default::default()
                    }
                    .serialize()
                    .into(),
                    RESOURCES => randr::GetScreenResourcesCurrentReply {
                        outputs: vec![7],
                        ..Default::default()
                    }
                    .serialize(),
                    PRIMARY => randr::GetOutputPrimaryReply {
                        output: 7,
                        ..Default::default()
                    }
                    .serialize()
                    .into(),
                    OUTPUT_INFO => randr::GetOutputInfoReply {
                        name: b"DP-1".to_vec(),
                        ..Default::default()
                    }
                    .serialize(),
                    OUTPUT_PROPERTY => {
                        let data = edids.next().expect("the EDID was read once too often");
                        randr::GetOutputPropertyReply {
                            format: 8,
                            type_: 19,
                            num_items: u32::try_from(data.len()).unwrap(),
                            data,
                            ..Default::default()
                        }
                        .serialize()
                    }
                    other => panic!("unexpected request {other}"),
                };
                stream.write_all(&reply(body, sequence)).unwrap();
            }
            requests
        }

        fn backend(edids: Vec<Vec<u8>>) -> (X11Backend, JoinHandle<Vec<u8>>) {
            let (client, server) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || serve(server, edids));
            let (stream, _) = DefaultStream::from_unix_stream(client).unwrap();
            let connection = RustConnection::connect_to_stream(stream, 0).unwrap();
            let backend = X11Backend {
                size_check: Cell::new(size_check_of(&connection)),
                connection,
                root: 1,
                screen: 0,
                display: None,
                physical: None,
                lost: OnceLock::new(),
            };
            (backend, server)
        }

        /// The EDID one pass over `edids` ends with, and the requests it made for it.
        fn pass(edids: Vec<Vec<u8>>) -> (Vec<u8>, Vec<u8>) {
            let (backend, server) = backend(edids);
            let Ok(Read::Done(mut state, _)) = backend.read_state() else {
                panic!("the pass did not finish");
            };
            drop(backend);
            let mut requests = server.join().unwrap();
            requests.retain(|request| [RESOURCES, OUTPUT_PROPERTY].contains(request));
            (state.outputs.remove(0).edid.unwrap().data, requests)
        }

        #[test]
        fn what_a_refusal_told_of_the_server_is_kept_with_the_connection() {
            let (backend, server) = backend(vec![]);
            let mut sender = X11Sender::new(&backend, 0);
            assert_eq!(sender.size_check(), SizeCheck::Unknown);
            sender.counts_twice();
            // The next apply has a sender of its own.
            let next = X11Sender::new(&backend, 0);
            assert_eq!(next.size_check(), SizeCheck::CountsTwice);
            drop(backend);
            server.join().unwrap();
        }

        #[test]
        fn a_good_edid_is_read_once() {
            let (edid, requests) = pass(vec![good()]);
            assert_eq!(edid, good());
            assert_eq!(requests, [RESOURCES, OUTPUT_PROPERTY, RESOURCES]);
        }

        #[test]
        fn a_bad_checksum_is_read_once_more() {
            let (edid, requests) = pass(vec![bad(1), good()]);
            assert_eq!(edid, good());
            // The check for a changed configuration comes after the second read as well.
            assert_eq!(
                requests,
                [
                    RESOURCES,
                    OUTPUT_PROPERTY,
                    RESOURCES,
                    OUTPUT_PROPERTY,
                    RESOURCES
                ]
            );
        }

        #[test]
        fn a_checksum_bad_twice_counts_as_read() {
            let (edid, requests) = pass(vec![bad(1), bad(2)]);
            assert_eq!(edid, bad(2));
            let reads = requests.iter().filter(|&&r| r == OUTPUT_PROPERTY).count();
            assert_eq!(reads, 2);
        }
    }

    #[test]
    fn untranslatable_state_is_read_again() {
        let calls = Cell::new(0);
        let read = scripted(
            vec![
                Ok(Read::Done(state(true), 0)),
                Ok(Read::Done(state(false), 0)),
            ],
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
                Ok(Read::Done(state(false), 0)),
            ],
            &calls,
        );
        assert!(read_outputs(read).is_ok());
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn translation_error_is_reported_after_the_last_attempt() {
        let calls = Cell::new(0);
        let reads = (0..ATTEMPTS)
            .map(|_| Ok(Read::Done(state(true), 0)))
            .collect();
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

    /// Records grabs and ungrabs; with `lost`, ungrabbing finds the connection gone.
    #[derive(Default)]
    struct Grabs {
        calls: std::cell::RefCell<Vec<&'static str>>,
        lost: bool,
    }

    impl Grab for Grabs {
        fn grab(&self) -> Result<(), ConnectionError> {
            self.calls.borrow_mut().push("grab");
            Ok(())
        }

        fn ungrab(&self) -> Result<(), ConnectionError> {
            self.calls.borrow_mut().push("ungrab");
            if self.lost {
                return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into());
            }
            Ok(())
        }
    }

    /// Answers the requests from a script; a request beyond it is a test failure.
    struct Scripted(std::vec::IntoIter<Result<(), SendError>>);

    impl Sender for Scripted {
        fn send(&mut self, _: &Request) -> Result<(), SendError> {
            self.0.next().expect("sent once too often")
        }
    }

    /// A plan of two steps on DP-1: turn its CRTC off, then make it primary.
    fn two_steps() -> (RandrState, ScreenInfo, Vec<plan::PlannedRequest>) {
        use crabrandr_core::backend::ApplyStep;
        use crabrandr_core::model::ConnectorName;
        let mut state = state(false);
        state.outputs[0].crtcs = vec![0x30];
        state.outputs[0].crtc = 0x30;
        state.crtcs = vec![CrtcInfo {
            id: 0x30,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            mode: 1,
            rotation: 1,
            rotations: 1,
            transform: CrtcInfo::IDENTITY,
            filter: Vec::new(),
            filter_params: Vec::new(),
            transforms: false,
        }];
        let screen = ScreenInfo {
            width: 1920,
            height: 1080,
            width_mm: 480,
            height_mm: 270,
            min_width: 8,
            min_height: 8,
            max_width: 4096,
            max_height: 4096,
        };
        let dp1 = Some(ConnectorName::new("DP-1"));
        let requests = vec![
            plan::PlannedRequest {
                step: ApplyStep::Disable,
                output: dp1.clone(),
                request: Request::SetCrtcConfig(plan::CrtcConfig {
                    crtc: 0x30,
                    x: 0,
                    y: 0,
                    mode: 0,
                    rotation: 1,
                    outputs: Vec::new(),
                }),
            },
            plan::PlannedRequest {
                step: ApplyStep::Primary,
                output: dp1,
                request: Request::SetOutputPrimary { output: 1 },
            },
        ];
        (state, screen, requests)
    }

    #[test]
    fn connection_lost_while_undoing_keeps_the_failed_step_through_the_ungrab() {
        use crabrandr_core::backend::ApplyStep;
        use crabrandr_core::model::ConnectorName;
        // The second step is refused; the connection is gone before the first undo, so
        // ending the grab fails as well.
        let (state, screen, requests) = two_steps();
        let mut sender = Scripted(
            vec![
                Ok(()),
                Err(SendError::Refused("X11 error Value".into())),
                Err(SendError::ConnectionLost("broken pipe".into())),
            ]
            .into_iter(),
        );
        let grabs = Grabs {
            lost: true,
            ..Grabs::default()
        };
        let lost = OnceLock::new();
        let outcome = under_grab(&grabs, &lost, || {
            Grabbed::Done(exec::execute(&mut sender, &state, &screen, &requests), None)
        });
        let Ok(Grabbed::Done(result, _)) = outcome else {
            panic!("the apply's own error is lost");
        };
        assert_eq!(
            result,
            Err(ApplyError::RollbackFailed {
                output: Some(ConnectorName::new("DP-1")),
                step: ApplyStep::Primary,
                reason: "X11 error Value".into(),
                rollback_reason: "undoing step 'configure' on DP-1: connection lost: broken pipe"
                    .into(),
            })
        );
        assert_eq!(*grabs.calls.borrow(), ["grab", "ungrab"]);
        assert!(
            matches!(lost.get(), Some(BackendError::ConnectionLost(_))),
            "the backend is finished"
        );
    }

    #[test]
    fn failed_ungrab_after_a_successful_apply_is_reported() {
        let (state, screen, requests) = two_steps();
        let mut sender = Scripted(vec![Ok(()), Ok(())].into_iter());
        let grabs = Grabs {
            lost: true,
            ..Grabs::default()
        };
        let lost = OnceLock::new();
        let outcome = under_grab(&grabs, &lost, || {
            Grabbed::Done(exec::execute(&mut sender, &state, &screen, &requests), None)
        });
        assert!(
            matches!(
                outcome,
                Err(ApplyError::Backend(BackendError::ConnectionLost(_)))
            ),
            "{:?}",
            outcome.err()
        );
        assert!(lost.get().is_some());
    }

    #[test]
    fn released_grab_is_ended_once() {
        let grabs = Grabs::default();
        ServerGrab::new(&grabs).unwrap().release().unwrap();
        assert_eq!(*grabs.calls.borrow(), ["grab", "ungrab"]);
    }

    #[test]
    fn panic_under_the_grab_ends_it() {
        let grabs = Grabs::default();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _grab = ServerGrab::new(&grabs).unwrap();
            panic!("a bug between grab and ungrab");
        }));
        assert!(caught.is_err());
        assert_eq!(*grabs.calls.borrow(), ["grab", "ungrab"]);
    }

    #[test]
    fn early_return_under_the_grab_ends_it() {
        fn apply(grabs: &Grabs) -> Result<(), BackendError> {
            let _grab = ServerGrab::new(grabs)?;
            Err(BackendError::Request(
                "refused before the first request".into(),
            ))
        }
        let grabs = Grabs::default();
        assert!(apply(&grabs).is_err());
        assert_eq!(*grabs.calls.borrow(), ["grab", "ungrab"]);
    }

    /// Tests against a live X server, opt-in: they change its configuration, so they run
    /// only on the display `CRABRANDR_TEST_DISPLAY` names and never fall back to
    /// `$DISPLAY`. Point it at a private Xvfb with its default output and a 1280x1024
    /// screen, never at the display you work on:
    ///
    /// ```sh
    /// Xvfb :87 -screen 0 1280x1024x24 -nolisten tcp &
    /// CRABRANDR_TEST_DISPLAY=:87 cargo test -p crabrandr-x11 -- --ignored
    /// ```
    ///
    /// Xvfb cannot change its screen size, so every layout here keeps it.
    mod live {
        use crabrandr_core::backend::ApplyStep;
        use crabrandr_core::model::{
            ConnectorName, OutputConfig, OutputSettings, Position, Reflection, RequestedMode,
            Rotation, Scale,
        };

        use super::super::*;
        use crate::{exec, plan};

        fn display() -> String {
            std::env::var("CRABRANDR_TEST_DISPLAY").expect(
                "set CRABRANDR_TEST_DISPLAY to a private Xvfb display: these tests change \
                 its configuration",
            )
        }

        /// Xvfb's one output showing `width`x`height` at `x`,`y`.
        fn layout(width: u32, height: u32, x: i32, y: i32, primary: bool) -> ResolvedLayout {
            let settings = OutputSettings {
                mode: RequestedMode {
                    width,
                    height,
                    refresh: None,
                    interlaced: false,
                },
                position: Position { x, y },
                rotation: Rotation::Normal,
                reflection: Reflection::Normal,
                scale: Scale::ONE,
                primary,
            };
            ResolvedLayout {
                outputs: [(
                    ConnectorName::new("screen"),
                    OutputConfig::Enabled(settings),
                )]
                .into(),
            }
        }

        /// The whole screen, primary.
        fn full() -> ResolvedLayout {
            layout(1280, 1024, 0, 0, true)
        }

        /// A quarter of the screen in its bottom right corner, so the screen keeps its
        /// size; no primary output.
        fn corner() -> ResolvedLayout {
            layout(640, 512, 640, 512, false)
        }

        /// Gives Xvfb's output a 640x512 mode next to its 1280x1024 one.
        fn add_small_mode(backend: &X11Backend) {
            let conn = &backend.connection;
            let state = backend.read_raw_state().unwrap();
            let output = state
                .outputs
                .iter()
                .find(|output| output.name == b"screen")
                .expect("an Xvfb output named screen");
            let name = b"640x512";
            let info = randr::ModeInfo {
                width: 640,
                height: 512,
                name_len: name.len() as u16,
                ..Default::default()
            };
            let mode = conn
                .randr_create_mode(backend.root, info, name)
                .unwrap()
                .reply()
                .unwrap()
                .mode;
            conn.randr_add_output_mode(output.id, mode)
                .unwrap()
                .check()
                .unwrap();
        }

        /// Refuses request number `at` without sending it; sends the others.
        struct FailAt<'a> {
            inner: X11Sender<'a>,
            at: usize,
            count: usize,
        }

        impl Sender for FailAt<'_> {
            fn send(&mut self, request: &Request) -> Result<(), SendError> {
                let number = self.count;
                self.count += 1;
                if number == self.at {
                    return Err(SendError::Refused("injected".into()));
                }
                self.inner.send(request)
            }
        }

        fn shown(backend: &X11Backend) -> OutputSettings {
            *backend.query().unwrap()[0].current.settings().unwrap()
        }

        #[test]
        #[ignore = "changes the configuration of the X server CRABRANDR_TEST_DISPLAY names"]
        fn applies_and_rolls_back_on_a_private_server() {
            let mut backend = X11Backend::connect(Some(&display())).unwrap();
            let physical = backend.physical.unwrap();
            assert_eq!(
                (physical.width, physical.height),
                (1280, 1024),
                "start Xvfb at 1280x1024"
            );
            add_small_mode(&backend);

            // What the output can do is read from the server: a backend that reports
            // nothing leaves the editor offering what no CRTC can do.
            let able = backend.capabilities().unwrap();
            let screen = ConnectorName::new("screen");
            assert!(
                able.get(&screen)
                    .is_some_and(|able| !able.orientations.is_empty()),
                "{able:?}"
            );

            backend.apply(&full()).unwrap();
            let settings = shown(&backend);
            assert_eq!(
                (settings.mode.width, settings.position.x, settings.primary),
                (1280, 0, true)
            );
            backend.apply(&corner()).unwrap();
            let settings = shown(&backend);
            assert_eq!(
                (settings.mode.width, settings.position, settings.primary),
                (640, Position { x: 640, y: 512 }, false)
            );
            assert_eq!(
                backend.physical,
                Some(physical),
                "the screen keeps its size"
            );

            // A refusal at every step of the way back to the full screen restores the
            // corner layout.
            let (state, timestamp, screen) = backend.read_for_apply(physical).unwrap().unwrap();
            let requests = plan::plan(&state, &screen, &full(), SizeCheck::Sound).unwrap();
            assert_eq!(
                requests
                    .iter()
                    .map(|planned| planned.step)
                    .collect::<Vec<_>>(),
                [ApplyStep::Configure, ApplyStep::Primary]
            );
            for at in 0..requests.len() {
                let mut sender = FailAt {
                    inner: X11Sender::new(&backend, timestamp),
                    at,
                    count: 0,
                };
                let result = exec::execute(&mut sender, &state, &screen, &requests);
                assert_eq!(
                    result,
                    Err(ApplyError::StepFailed {
                        output: requests[at].output.clone(),
                        step: requests[at].step,
                        reason: "injected".into(),
                        retryable: false,
                    })
                );
                assert_eq!(backend.read_raw_state().unwrap(), state, "refused at {at}");
            }
            backend.apply(&full()).unwrap();
            assert_eq!(shown(&backend).mode.width, 1280);

            // The server's own refusal comes back as one, and changes nothing.
            let mut sender = X11Sender::new(&backend, timestamp);
            let too_large = Request::SetScreenSize {
                width: screen.max_width,
                height: screen.max_height.saturating_add(1),
                width_mm: 100,
                height_mm: 100,
            };
            assert_eq!(
                sender.send(&too_large),
                Err(SendError::Refused("X11 error Value".into()))
            );
            assert_eq!(shown(&backend).mode.width, 1280);

            // What a refused screen size is explained with is what the server has.
            let shown = sender.read_back().expect("the state can be read");
            assert_eq!(shown.state, backend.read_raw_state().unwrap());

            // A panic under the grab ends it while the backend lives on: another client is
            // answered.
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _grab = ServerGrab::new(&backend.connection).unwrap();
                backend.connection.flush().unwrap();
                panic!("a bug between grab and ungrab");
            }));
            assert!(caught.is_err());
            let (answered, answer) = std::sync::mpsc::channel();
            let display = display();
            std::thread::spawn(move || {
                let other = X11Backend::connect(Some(&display)).unwrap();
                let _ = answered.send(other.query().map(|outputs| outputs.len()));
            });
            assert_eq!(
                answer.recv_timeout(std::time::Duration::from_secs(5)),
                Ok(Ok(1)),
                "the server is still grabbed"
            );
        }
    }
}
