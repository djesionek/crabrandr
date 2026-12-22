//! The size of the windows against the screen they open on (R-GUI-7): no window is larger
//! than it.
//!
//! A new window is placed by the window manager; i3 puts it on the focused output. So the
//! screen taken is the monitor of the focused window, else the one the pointer is on. The
//! chooser is moved off a laptop panel behind a closed lid, where nobody sees it ([`spot`]).

use crabrandr_core::{
    lid::{LidReading, LidState},
    model::ConnectorName,
};
use iced::Size;
use x11rb::{
    connection::Connection,
    protocol::{
        randr::ConnectionExt as _,
        xproto::{AtomEnum, ConnectionExt},
    },
    rust_connection::RustConnection,
};

use crate::tray::menu::Rect;

/// The editor's window where the screen has room for it, in logical pixels.
const EDITOR: Size = Size::new(1024.0, 768.0);
/// The smallest the editor still shows all its controls and a canvas in.
const EDITOR_LEAST: Size = Size::new(640.0, 480.0);
/// The pixels left for the window manager's borders and title bar.
const FRAME: (u32, u32) = (8, 48);

/// The room a window has on a screen of this size.
pub(crate) fn room((width, height): (u32, u32)) -> (f32, f32) {
    let less = |screen: u32, frame: u32| screen.saturating_sub(frame).max(1) as f32;
    (less(width, FRAME.0), less(height, FRAME.1))
}

/// The largest scale, `scale` at most, at which a window of `size` logical pixels fits.
fn at_most(scale: f32, size: Size, (width, height): (f32, f32)) -> f32 {
    scale.min(width / size.width).min(height / size.height)
}

/// The editor's size in logical pixels and the scale to draw it at, on `screen` (in
/// pixels; unknown: as asked). The window gives up room before the scale does; the scale is
/// lowered only where even the smallest usable window would not fit at it.
pub fn editor(screen: Option<(u32, u32)>, scale: f32) -> (Size, f32) {
    let Some(screen) = screen else {
        return (EDITOR, scale);
    };
    let room = room(screen);
    let scale = at_most(scale, EDITOR_LEAST, room);
    // The hair added keeps a quotient that is whole from being rounded down to one less.
    let logical = |room: f32| (room / scale + 0.001).floor();
    let size = Size::new(
        EDITOR.width.min(logical(room.0)),
        EDITOR.height.min(logical(room.1)),
    );
    (size, scale)
}

/// The scale to draw a window of the fixed `size` at so that it fits `screen`.
pub fn fixed(screen: Option<(u32, u32)>, size: Size, scale: f32) -> f32 {
    screen.map_or(scale, |screen| at_most(scale, size, room(screen)))
}

/// Where the top of a window at `at`, to be made `height` pixels high, has to move so that
/// it ends above the bottom of `monitor`; `None` where it fits, or is not on that monitor
/// at all. A window of a given position grows downward only.
pub fn lifted(monitor: Rect, at: (f32, f32), height: f32) -> Option<f32> {
    if !monitor.contains(at.0 as i32, at.1 as i32) {
        return None;
    }
    let top = monitor.y as f32;
    // As much is left below as the window manager's frame may take, or a bar.
    let bottom = (monitor.y + monitor.height) as f32 - (FRAME.1 / 2) as f32;
    let fitting = (bottom - height).floor().max(top);
    (fitting < at.1).then_some(fitting)
}

/// The monitor a new window opens on: the one holding `focused`, else `pointer`, else the
/// first.
fn pick(
    monitors: &[Rect],
    focused: Option<(i32, i32)>,
    pointer: Option<(i32, i32)>,
) -> Option<Rect> {
    [focused, pointer]
        .into_iter()
        .flatten()
        .find_map(|(x, y)| monitors.iter().find(|m| m.contains(x, y)))
        .or_else(|| monitors.first())
        .copied()
}

/// A lit monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Monitor {
    area: Rect,
    /// It is the laptop's built-in panel (R-PROF-8).
    internal: bool,
}

/// Where the chooser belongs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spot {
    pub monitor: Rect,
    /// The window manager may open it on the panel behind the closed lid, so it is to be
    /// moved to `monitor` once it is open.
    pub move_there: bool,
}

/// What [`pick`] says, except that with the lid closed a monitor beside the panel is taken
/// while there is one. The lid is read only when it matters.
fn choose(
    monitors: &[Monitor],
    focused: Option<(i32, i32)>,
    pointer: Option<(i32, i32)>,
    lid: impl FnOnce() -> Option<LidReading>,
) -> Option<Spot> {
    let areas = |all: bool| -> Vec<Rect> {
        let seen = monitors.iter().filter(|m| all || !m.internal);
        seen.map(|m| m.area).collect()
    };
    let external = areas(false);
    let move_there = !external.is_empty()
        && external.len() < monitors.len()
        && lid() == Some(LidReading::Lid(LidState::Closed));
    let candidates = if move_there { external } else { areas(true) };
    Some(Spot {
        monitor: pick(&candidates, focused, pointer)?,
        move_there,
    })
}

/// Where the top left corner of a window of `size` pixels goes to be in the middle of
/// `monitor`.
pub fn centred(monitor: Rect, size: Size) -> (f32, f32) {
    let middle = |from: i32, room: i32, taken: f32| {
        from as f32 + ((room as f32 - taken) / 2.0).max(0.0).floor()
    };
    (
        middle(monitor.x, monitor.width, size.width),
        middle(monitor.y, monitor.height, size.height),
    )
}

/// The size of a monitor in pixels.
pub fn size_of(monitor: Rect) -> Option<(u32, u32)> {
    Some((
        u32::try_from(monitor.width).ok()?,
        u32::try_from(monitor.height).ok()?,
    ))
}

/// The monitor a window opens on now, in root window pixels; `None` when the display cannot
/// tell.
pub fn opening() -> Option<Rect> {
    let (monitors, focused, pointer) = read()?;
    choose(&monitors, focused, pointer, || None).map(|spot| spot.monitor)
}

/// Where the chooser belongs now, by [`opening`] and the lid.
pub fn spot(lid: impl FnOnce() -> Option<LidReading>) -> Option<Spot> {
    let (monitors, focused, pointer) = read()?;
    choose(&monitors, focused, pointer, lid)
}

/// A point in root window pixels, where there is one.
type At = Option<(i32, i32)>;

/// The lit monitors, the middle of the focused window and the pointer.
fn read() -> Option<(Vec<Monitor>, At, At)> {
    let (x, screen) = RustConnection::connect(None).ok()?;
    let root = x.setup().roots.get(screen)?.root;
    // A monitor has the name of its output, unless the user defined it.
    let internal = |name: u32| {
        x.get_atom_name(name)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| {
                ConnectorName::new(String::from_utf8_lossy(&reply.name)).is_internal()
            })
    };
    let monitors: Vec<Monitor> = x
        .randr_get_monitors(root, true)
        .ok()?
        .reply()
        .ok()?
        .monitors
        .iter()
        .map(|m| Monitor {
            area: Rect {
                x: m.x.into(),
                y: m.y.into(),
                width: m.width.into(),
                height: m.height.into(),
            },
            internal: internal(m.name),
        })
        .collect();
    let pointer = x
        .query_pointer(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|p| (p.root_x.into(), p.root_y.into()));
    Some((monitors, focused(&x, root), pointer))
}

/// The centre of the window that has the focus, as the window manager names it.
fn focused(x: &RustConnection, root: u32) -> Option<(i32, i32)> {
    let atom = x
        .intern_atom(true, b"_NET_ACTIVE_WINDOW")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let window = x
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()
        .filter(|&window| window != 0)?;
    let size = x.get_geometry(window).ok()?.reply().ok()?;
    let at = x
        .translate_coordinates(window, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some((
        i32::from(at.dst_x) + i32::from(size.width) / 2,
        i32::from(at.dst_y) + i32::from(size.height) / 2,
    ))
}

#[cfg(test)]
mod tests;
