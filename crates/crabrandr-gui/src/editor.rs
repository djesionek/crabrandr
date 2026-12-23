//! The editor's canvas (R-GUI-1): the outputs drawn to scale, arranged by dragging. The
//! settings of the selected output (R-GUI-2) are in [`settings`].
//!
//! [`Editor`] holds the layout and what a drag does to it; it changes nothing but its own
//! copy. The canvas widget only turns pointer events into [`Input`]s and draws.
//!
//! Positions: while an output is being dragged it may lie anywhere, also at negative
//! positions. Letting go moves all enabled outputs together so that the layout starts at
//! 0,0 again, as the X screen does ([`Editor::update`] on [`Input::Release`]).
//!
//! A change of the connected monitors while edits are not applied (R-GUI-8): see
//! [`Editor::follow`]. Undo, redo and reset (R-GUI-9) are in [`steps`].

use crabrandr_core::model::{
    Capabilities, ConnectorName, Layout, Mode, MonitorId, OutputConfig, OutputSettings, Position,
};
use iced::{
    Element, Font, Length, Point, Rectangle, Renderer, Size, Theme,
    advanced::{self, text::Paragraph as _},
    alignment, keyboard, mouse,
    widget::{Action, canvas},
};

use crabrandr::cli::Current;

mod label;
pub mod settings;
mod steps;

pub use settings::{Edit, Resolution};

use crate::{
    geometry::{Finding, Rect, Viewport, draw_order, findings, footprint, hit, origin, snap},
    session::Session,
    style::{self, Tone},
};

/// How close, in canvas pixels, an edge has to come to snap.
const SNAP: f64 = 12.0;
/// How far, in canvas pixels, the pointer has to move before a press is a drag, so that a
/// click moves nothing.
const DRAG_START: f64 = 3.0;
/// The furthest apart a drag takes two positions, so that a layout starting at 0,0 stays
/// within RandR's 16-bit positions.
const FURTHEST: i64 = i16::MAX as i64;

/// One connected monitor as the editor shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    pub connector: ConnectorName,
    pub monitor: MonitorId,
    pub config: OutputConfig,
    /// Every mode the output offers.
    pub modes: Vec<Mode>,
    pub preferred_mode: Option<Mode>,
    /// `None` when the backend cannot tell, which offers everything.
    pub capabilities: Option<Capabilities>,
}

/// The connected monitors and how they are configured now. Reads only; blocks.
pub fn read(session: &Session) -> anyhow::Result<Vec<Monitor>> {
    let backend = (session.connect)()?;
    let current = Current::read(
        backend.as_ref(),
        (session.lid)(),
        session.settings.lid_aware,
    )?;
    let mut capabilities = backend.capabilities()?;
    Ok(current
        .monitors
        .into_iter()
        .map(|connected| Monitor {
            capabilities: capabilities.remove(&connected.connector),
            connector: connected.connector,
            monitor: connected.monitor,
            config: connected.current,
            modes: connected.modes,
            preferred_mode: connected.preferred_mode,
        })
        .collect())
}

/// What the pointer does on the canvas. Points and sizes are in canvas pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    Press {
        at: (f64, f64),
        canvas: (f64, f64),
    },
    Move {
        at: (f64, f64),
        /// Off while Shift is held.
        snap: bool,
    },
    Release,
}

#[derive(Debug, Clone, Copy)]
struct Drag {
    /// Which of the monitors.
    monitor: usize,
    /// Kept for the whole drag: the canvas must not rescale under the pointer.
    view: Viewport,
    pressed: (f64, f64),
    /// From the output's top left corner to where it was taken, in screen pixels.
    grab: (f64, f64),
    started: bool,
}

#[derive(Debug, Default)]
pub struct Editor {
    monitors: Vec<Monitor>,
    drag: Option<Drag>,
    /// Which of the monitors the settings are shown for.
    selected: usize,
    /// The monitors as last read from the display: what differs from them is an edit not
    /// applied.
    read: Vec<Monitor>,
    /// Edits kept across a change of the setup (R-GUI-8), marked on the canvas.
    carried: Vec<MonitorId>,
    /// Edits of monitors that went away or offer something else now, set aside until the
    /// same monitor, offering the same, is connected again (R-GUI-8). At most one entry for
    /// a monitor and what it offers.
    aside: Vec<Monitor>,
    /// What undo and redo go through (R-GUI-9).
    steps: steps::Steps,
    /// The state before the drag under way, once it has started.
    grabbed: Option<steps::State>,
}

/// What [`Editor::follow`] did, for the window to say (R-GUI-8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Followed {
    /// The setup changed: a monitor came, went, or offers something else now.
    pub setup_changed: bool,
    /// Connected now and not before.
    pub came: Vec<ConnectorName>,
    /// Connected before and not now.
    pub went: Vec<ConnectorName>,
    /// Still connected, but offering other modes or capabilities, or on another connector.
    pub changed: Vec<ConnectorName>,
    /// Outputs whose edits are kept.
    pub kept: Vec<ConnectorName>,
    /// Outputs whose edits set aside earlier are back, as the monitor is.
    pub restored: Vec<ConnectorName>,
    /// Outputs connected now whose edits stay set aside, as they do not fit it as it is.
    pub waiting: Vec<ConnectorName>,
    /// Outputs whose edits set aside earlier are dropped, as the monitor, offering the
    /// same, was edited anew.
    pub superseded: Vec<ConnectorName>,
    /// Outputs whose edits are set aside or dropped, and why.
    pub dropped: Vec<(ConnectorName, Dropped)>,
}

impl Followed {
    /// How the monitors changed from `before` to `now`; nothing yet of edits.
    pub fn between(before: &[Monitor], now: &[Monitor]) -> Self {
        let connectors = |monitors: Vec<&Monitor>| -> Vec<ConnectorName> {
            monitors.into_iter().map(|m| m.connector.clone()).collect()
        };
        Self {
            setup_changed: crate::trial::setup_changed(before, now),
            came: connectors(
                now.iter()
                    .filter(|m| !before.iter().any(|b| b.monitor == m.monitor))
                    .collect(),
            ),
            went: connectors(
                before
                    .iter()
                    .filter(|b| !now.iter().any(|m| m.monitor == b.monitor))
                    .collect(),
            ),
            changed: connectors(
                now.iter()
                    .filter(|m| {
                        before
                            .iter()
                            .any(|b| b.monitor == m.monitor && !same_offer(b, m))
                    })
                    .collect(),
            ),
            ..Self::default()
        }
    }
}

/// Why an edit was not kept across a change of the setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// The monitor is gone; its edits are set aside in case it comes back.
    Gone,
    /// It offers other modes or capabilities now; its edits are set aside in case it
    /// offers what it did again.
    Changed,
    /// Kept, the edits would leave no output on (R-X11-5); they are dropped.
    NothingOn,
}

impl Followed {
    /// Whether there is anything to tell: the setup changed, or edits were kept, came
    /// back, wait or went.
    pub fn is_news(&self) -> bool {
        self.setup_changed
            || !self.restored.is_empty()
            || !self.waiting.is_empty()
            || !self.superseded.is_empty()
            || !self.dropped.is_empty()
    }
}

/// Whether the edits made of `edited` fit `now`: the same monitor offering the same, on
/// whichever connector.
fn fits(now: &Monitor, edited: &Monitor) -> bool {
    now.monitor == edited.monitor
        && now.modes == edited.modes
        && now.preferred_mode == edited.preferred_mode
        && now.capabilities == edited.capabilities
}

/// Whether `a` and `b` are the same monitor offering the same, on the same connector.
fn same_offer(a: &Monitor, b: &Monitor) -> bool {
    a.monitor == b.monitor
        && a.connector == b.connector
        && a.modes == b.modes
        && a.preferred_mode == b.preferred_mode
        && a.capabilities == b.capabilities
}

fn rect(settings: &OutputSettings) -> Rect {
    let (w, h) = footprint(settings);
    Rect {
        x: settings.position.x.into(),
        y: settings.position.y.into(),
        w,
        h,
    }
}

/// The coordinate of the dragged output, kept within [`FURTHEST`] of those of all others.
/// Only it is limited: the others must not move against each other.
fn within(to: i64, others: impl Iterator<Item = i64> + Clone) -> i64 {
    let low = others.clone().max().unwrap_or(0) - FURTHEST;
    let high = others.min().unwrap_or(0) + FURTHEST;
    // Not `clamp`, which panics on others that are already further apart than that.
    to.max(low).min(high)
}

fn position(x: i64, y: i64) -> Position {
    let clamp = |v: i64| v.clamp(i32::MIN.into(), i32::MAX.into()) as i32;
    Position {
        x: clamp(x),
        y: clamp(y),
    }
}

impl Editor {
    /// Takes the monitors as read from the display, ending any drag. Edits not applied are
    /// dropped; those set aside for monitors not connected are not, as nothing applied
    /// touched them (R-GUI-8): should such a monitor be among `monitors`, they are back,
    /// as after [`Editor::follow`].
    pub fn load(&mut self, monitors: Vec<Monitor>) -> Followed {
        self.read = monitors.clone();
        self.monitors = monitors;
        self.start_anew();
        self.selected = 0;
        self.carried.clear();
        self.follow(self.read.clone())
    }

    /// Takes what the editor shows as what was read, so that none of it counts as an edit:
    /// for after a trial that leaves it on screen, or leaves the screen unknown. The next
    /// reading ([`Editor::follow`]) then shows the screen.
    pub fn accept(&mut self) {
        self.read = self.monitors.clone();
        self.start_anew();
        self.carried.clear();
    }

    /// Takes the monitors as read from the display again, keeping the edits not applied
    /// where they still fit (R-GUI-8). A monitor is known by its identity, whichever
    /// connector it is on now:
    ///
    /// - a monitor still connected, offering the same, keeps its edits;
    /// - the edits of a monitor that is gone, or offers other modes or capabilities now, are
    ///   set aside, and come back once it is connected offering what it did, however long
    ///   that takes while the window is open; until then they wait, and are named as
    ///   waiting whenever the monitor is connected without fitting them; edits of the same
    ///   monitor made while it offers something else are held beside them, and newer ones
    ///   made while it offers the same replace them, which is reported;
    /// - kept edits that would leave no output on are dropped; edits that would come back
    ///   so stay aside.
    ///
    /// Without edits kept or back, the editor shows exactly what was read. Kept edits are
    /// marked on the canvas once the setup changed, edits back always. Should they leave
    /// the layout off 0,0, it is moved back there, as after a drag.
    ///
    /// A reading that says the same as the one before and brings no edits back leaves
    /// everything as it is, a drag under way and the steps of undo and redo included; after
    /// any other the steps start anew (R-GUI-9).
    pub fn follow(&mut self, now: Vec<Monitor>) -> Followed {
        let mut followed = Followed::between(&self.read, &now);

        let selected = self.monitors.get(self.selected).map(|m| m.monitor.clone());
        let mut next = now.clone();
        let mut kept = Vec::new();
        let mut set_aside = Vec::new();
        for (edited, was) in self.monitors.iter().zip(&self.read) {
            if edited.config == was.config {
                continue;
            }
            match next.iter_mut().find(|m| m.monitor == edited.monitor) {
                Some(m) if fits(m, edited) => {
                    if m.config != edited.config {
                        m.config = edited.config;
                        kept.push(m.monitor.clone());
                        followed.kept.push(m.connector.clone());
                    }
                }
                found => {
                    let why = if found.is_some() {
                        Dropped::Changed
                    } else {
                        Dropped::Gone
                    };
                    followed.dropped.push((edited.connector.clone(), why));
                    if let Some(older) = self.aside.iter().position(|a| fits(a, edited))
                        && self.aside.remove(older).config != edited.config
                    {
                        followed.superseded.push(edited.connector.clone());
                    }
                    set_aside.push(edited.clone());
                    self.aside.push(edited.clone());
                }
            }
        }
        let mut restored = Vec::new();
        let mut waiting = Vec::new();
        // Set aside under what the monitor offers now, and edited anew under it: the newer
        // edits win, if they are kept.
        let mut replaced = Vec::new();
        self.aside.retain(|set| {
            if set_aside.iter().any(|new| fits(new, set)) {
                return true;
            }
            let Some(m) = next.iter_mut().find(|m| m.monitor == set.monitor) else {
                return true;
            };
            if !fits(m, set) {
                if !waiting.contains(&m.connector) {
                    waiting.push(m.connector.clone());
                }
                return true;
            }
            if kept.contains(&m.monitor) {
                replaced.push(set.clone());
                return false;
            }
            if m.config != set.config {
                m.config = set.config;
                restored.push(set.clone());
            }
            false
        });
        if !next.iter().any(|m| m.config.is_enabled()) {
            for m in &mut next {
                let read = now.iter().find(|r| r.monitor == m.monitor);
                if kept.contains(&m.monitor) {
                    m.config = read.map_or(m.config, |r| r.config);
                    followed
                        .dropped
                        .push((m.connector.clone(), Dropped::NothingOn));
                } else if let Some(set) = restored.iter().find(|r| r.monitor == m.monitor) {
                    m.config = read.map_or(m.config, |r| r.config);
                    self.aside.push(set.clone());
                    waiting.push(m.connector.clone());
                }
            }
            followed.kept.clear();
            kept.clear();
            restored.clear();
            for set in replaced.drain(..) {
                waiting.extend(
                    next.iter()
                        .filter(|m| m.monitor == set.monitor && !waiting.contains(&m.connector))
                        .map(|m| m.connector.clone())
                        .collect::<Vec<_>>(),
                );
                self.aside.push(set);
            }
        }
        for set in replaced {
            if let Some(m) = next.iter().find(|m| m.monitor == set.monitor)
                && m.config != set.config
            {
                followed.superseded.push(m.connector.clone());
            }
        }
        followed.restored = restored
            .iter()
            .filter_map(|set| next.iter().find(|m| m.monitor == set.monitor))
            .map(|m| m.connector.clone())
            .collect();
        followed.waiting = waiting;

        if now == self.read && next == self.monitors {
            return followed;
        }
        self.read = now;
        self.monitors = next;
        self.start_anew();
        self.selected = selected
            .and_then(|id| self.monitors.iter().position(|m| m.monitor == id))
            .unwrap_or(0);
        self.carried
            .retain(|id| self.read.iter().any(|m| &m.monitor == id));
        let marked = restored
            .into_iter()
            .map(|set| set.monitor)
            .chain(kept.iter().filter(|_| followed.setup_changed).cloned());
        for id in marked {
            if !self.carried.contains(&id) {
                self.carried.push(id);
            }
        }
        let carried = std::mem::take(&mut self.carried);
        self.carried = carried
            .into_iter()
            .filter(|id| self.is_edited(id))
            .collect();
        // Only edits move the layout: without them it is what the display showed.
        if !followed.kept.is_empty() || !followed.restored.is_empty() {
            let (_, rects) = self.placed();
            if !rects.is_empty() && origin(&rects) != (0, 0) {
                self.normalize();
            }
        }
        followed
    }

    /// The monitors whose edits are set aside, until each is connected offering what it
    /// did.
    pub fn aside(&self) -> impl Iterator<Item = &ConnectorName> {
        self.aside.iter().map(|m| &m.connector)
    }

    /// Whether the monitor's settings differ from what the display showed when last read.
    fn is_edited(&self, id: &MonitorId) -> bool {
        let config =
            |monitors: &[Monitor]| monitors.iter().find(|m| &m.monitor == id).map(|m| m.config);
        config(&self.monitors) != config(&self.read)
    }

    /// Whether any setting differs from what the display showed when last read.
    pub fn has_edits(&self) -> bool {
        self.monitors.iter().any(|m| self.is_edited(&m.monitor))
    }

    /// The outputs whose edits were kept across a change of the setup and are not applied
    /// yet, as the canvas marks them.
    pub fn carried(&self) -> Vec<&ConnectorName> {
        self.monitors
            .iter()
            .filter(|m| self.carried.contains(&m.monitor) && self.is_edited(&m.monitor))
            .map(|m| &m.connector)
            .collect()
    }

    /// The monitors as last read, with the settings as edited so far.
    pub fn monitors(&self) -> &[Monitor] {
        &self.monitors
    }

    /// The layout as edited so far.
    pub fn layout(&self) -> Layout {
        Layout {
            outputs: self
                .monitors
                .iter()
                .map(|m| (m.monitor.clone(), m.config))
                .collect(),
        }
    }

    /// The enabled outputs: which monitor, and where.
    fn placed(&self) -> (Vec<usize>, Vec<Rect>) {
        self.monitors
            .iter()
            .enumerate()
            .filter_map(|(i, m)| Some((i, rect(m.config.settings()?))))
            .unzip()
    }

    fn move_to(&mut self, monitor: usize, to: Position) {
        if let OutputConfig::Enabled(settings) = &mut self.monitors[monitor].config {
            settings.position = to;
        }
    }

    pub fn update(&mut self, input: Input) {
        match input {
            Input::Press { at, canvas } => {
                // A release that never arrived.
                self.update(Input::Release);
                let (monitors, rects) = self.placed();
                let view = Viewport::fit(&rects, canvas);
                let point = view.point_to_screen(at);
                let taken = hit(&rects, point);
                if let Some(i) = taken {
                    self.selected = monitors[i];
                }
                self.drag = taken.map(|i| Drag {
                    monitor: monitors[i],
                    view,
                    pressed: at,
                    grab: (point.0 - rects[i].x as f64, point.1 - rects[i].y as f64),
                    started: false,
                });
            }
            Input::Move { at, snap: snapping } => {
                let Some(mut drag) = self.drag else { return };
                if !drag.started
                    && (at.0 - drag.pressed.0).hypot(at.1 - drag.pressed.1) >= DRAG_START
                {
                    drag.started = true;
                    self.grabbed = Some(self.state());
                }
                self.drag = Some(drag);
                if !drag.started {
                    return;
                }
                let (monitors, mut rects) = self.placed();
                let Some(i) = monitors.iter().position(|&m| m == drag.monitor) else {
                    return;
                };
                let mut moving = rects.remove(i);
                let point = drag.view.point_to_screen(at);
                moving.x = (point.0 - drag.grab.0).round() as i64;
                moving.y = (point.1 - drag.grab.1).round() as i64;
                if snapping {
                    let threshold = (SNAP / drag.view.scale).round() as i64;
                    (moving.x, moving.y) = snap(moving, &rects, threshold);
                }
                let to = position(
                    within(moving.x, rects.iter().map(|r| r.x)),
                    within(moving.y, rects.iter().map(|r| r.y)),
                );
                self.move_to(drag.monitor, to);
            }
            Input::Release => {
                let Some(drag) = self.drag.take() else { return };
                if let Some(before) = self.grabbed.take() {
                    self.normalize();
                    self.step(before, Some(drag.monitor));
                }
            }
        }
    }

    /// Moves all enabled outputs together so that the layout starts at 0,0.
    fn normalize(&mut self) {
        let (monitors, rects) = self.placed();
        let (x, y) = origin(&rects);
        for (monitor, rect) in monitors.into_iter().zip(rects) {
            let to = position(rect.x - x, rect.y - y);
            self.move_to(monitor, to);
        }
    }

    /// The outputs as they are drawn on a canvas of this size.
    pub fn scene(&self, canvas: (f64, f64)) -> Scene {
        let (monitors, rects) = self.placed();
        let view = self
            .drag
            .map_or_else(|| Viewport::fit(&rects, canvas), |drag| drag.view);
        let area = |r: Rect| {
            let (x, y) = view.point_to_canvas((r.x as f64, r.y as f64));
            Rectangle {
                x: x as f32,
                y: y as f32,
                width: (r.w as f64 * view.scale) as f32,
                height: (r.h as f64 * view.scale) as f32,
            }
        };
        let point = |(x, y): (i64, i64)| {
            let (x, y) = view.point_to_canvas((x as f64, y as f64));
            Point::new(x as f32, y as f32)
        };
        let mut order = draw_order(&rects);
        // The dragged output is on top whatever its size.
        if let Some(drag) = self.drag {
            order.sort_by_key(|&i| monitors[i] == drag.monitor);
        }
        let found = findings(&rects);
        let flagged = |i| {
            found.iter().any(|finding| match *finding {
                Finding::Mirrored(..) => false,
                Finding::Overlap { a, b, .. } | Finding::Gap { a, b, .. } => a == i || b == i,
            })
        };
        let boxes = order
            .iter()
            .map(|&i| Shape {
                area: area(rects[i]),
                flagged: flagged(i),
                dragged: self.drag.is_some_and(|drag| drag.monitor == monitors[i]),
                selected: self.selected == monitors[i],
                primary: self.monitors[monitors[i]]
                    .config
                    .settings()
                    .is_some_and(|settings| settings.primary),
            })
            .collect();
        // Mirrored outputs cover each other, so they share one label.
        let mut labels: Vec<(Rect, Vec<&Monitor>)> = Vec::new();
        for (&i, &r) in monitors.iter().zip(&rects) {
            match labels.iter_mut().find(|(at, _)| *at == r) {
                Some((_, names)) => names.push(&self.monitors[i]),
                None => labels.push((r, vec![&self.monitors[i]])),
            }
        }
        let carried = self.carried();
        let labels = labels
            .into_iter()
            .map(|(r, monitors)| {
                let mut text = label(&monitors);
                if monitors.iter().any(|m| carried.contains(&&m.connector)) {
                    text.push_str(CARRIED_MARK);
                }
                (area(r), text)
            })
            .collect();
        let overlaps = found
            .iter()
            .filter_map(|finding| match *finding {
                Finding::Overlap { area: shared, .. } => Some(area(shared)),
                _ => None,
            })
            .collect();
        let gaps = found
            .iter()
            .filter_map(|finding| match *finding {
                Finding::Gap { from, to, .. } => Some((point(from), point(to))),
                _ => None,
            })
            .collect();
        Scene {
            boxes,
            labels,
            overlaps,
            gaps,
        }
    }

    /// The lines under the canvas: overlaps, gaps and mirrored pairs. What is off is said by
    /// the outputs' buttons.
    pub fn notes(&self) -> Vec<String> {
        self.messages().into_iter().map(|(_, note)| note).collect()
    }

    /// [`Editor::notes`], each with how serious it is.
    pub fn messages(&self) -> Vec<(Tone, String)> {
        let (monitors, rects) = self.placed();
        let name = |i: usize| &self.monitors[monitors[i]].connector;
        findings(&rects)
            .into_iter()
            .map(|finding| match finding {
                Finding::Mirrored(a, b) => {
                    (Tone::Info, format!("Mirrored: {} and {}", name(a), name(b)))
                }
                Finding::Overlap { a, b, area } => (
                    Tone::Warning,
                    format!(
                        "Overlap: {} and {} share {}x{} pixels",
                        name(a),
                        name(b),
                        area.w,
                        area.h
                    ),
                ),
                Finding::Gap { a, b, apart, .. } => {
                    let how = match apart {
                        (0, 0) => "touch at a corner only".to_owned(),
                        (x, 0) => format!("are {x} pixels apart across"),
                        (0, y) => format!("are {y} pixels apart down"),
                        (x, y) => format!("are {x} pixels apart across and {y} down"),
                    };
                    (
                        Tone::Warning,
                        format!("Gap: {} and {} {how}", name(a), name(b)),
                    )
                }
            })
            .collect()
    }

    pub fn view(&self) -> Element<'_, Input> {
        canvas(Canvas(self))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

/// The last line of the label of an output whose edits were kept across a change of the
/// setup (R-GUI-8).
pub const CARRIED_MARK: &str = "\nedits kept, not applied";

/// The names, the resolution and, where rotation or scale make it differ, the part of the
/// screen covered.
fn label(monitors: &[&Monitor]) -> String {
    let names: Vec<&str> = monitors.iter().map(|m| m.connector.as_str()).collect();
    let mut lines = vec![names.join(", ")];
    for settings in monitors.iter().filter_map(|m| m.config.settings()) {
        let mode = settings.mode;
        let (w, h) = footprint(settings);
        let mut line = format!("{}x{}", mode.width, mode.height);
        if (w, h) != (mode.width.into(), mode.height.into()) {
            line = format!("{line} as {w}x{h}");
        }
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines.join("\n")
}

/// One output on the canvas.
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    pub area: Rectangle,
    /// Overlaps another or has a gap to one.
    pub flagged: bool,
    pub dragged: bool,
    /// The settings shown are this output's.
    pub selected: bool,
    pub primary: bool,
}

/// What the canvas draws, in canvas pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Scene {
    /// Bottom first.
    pub boxes: Vec<Shape>,
    /// Text centred in the rectangle of its output.
    pub labels: Vec<(Rectangle, String)>,
    /// The parts two outputs share without being mirrored.
    pub overlaps: Vec<Rectangle>,
    /// Lines across the empty space between outputs.
    pub gaps: Vec<(Point, Point)>,
}

/// The side of a dot of the grid, and how far apart they are.
const DOT: f32 = 1.5;
const DOTS_APART: f32 = 24.0;

/// Where the dots of the grid lie along a side of this length.
fn steps(length: f32) -> impl Iterator<Item = f32> {
    let count = (length / DOTS_APART).ceil().max(0.0) as u16;
    (0..count).map(|i| (f32::from(i) + 0.5) * DOTS_APART)
}

fn inset(area: Rectangle, by: f32) -> Rectangle {
    Rectangle {
        x: area.x + by,
        y: area.y + by,
        width: (area.width - 2.0 * by).max(0.0),
        height: (area.height - 2.0 * by).max(0.0),
    }
}

fn rounded(area: Rectangle, radius: f32) -> canvas::Path {
    let size = Size::new(area.width, area.height);
    let radius = radius.min(size.width / 2.0).min(size.height / 2.0);
    canvas::Path::rounded_rectangle(area.position(), size, radius.into())
}

/// The "Primary" mark of an output: where it goes and the size of its text.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Badge {
    area: Rectangle,
    text: f32,
}

/// The sizes of the mark, the usual one first: width, height, text, and the room to the
/// output's edges.
const BADGES: [(f32, f32, f32, f32); 2] = [(56.0, 18.0, 11.0, 8.0), (40.0, 12.0, 8.5, 2.0)];

/// Where the mark of an output with a label of this height goes: in its top left corner,
/// smaller where the usual size does not fit inside the output above the label, and none
/// where neither does. The label is in the middle, so there is as much room below it.
fn badge(area: Rectangle, label: f32) -> Option<Badge> {
    let free = (area.height - label) / 2.0;
    BADGES
        .into_iter()
        .find_map(|(width, height, text, margin)| {
            if area.width < width + 2.0 * margin || free < height + margin {
                return None;
            }
            Some(Badge {
                area: Rectangle {
                    x: area.x + margin,
                    y: area.y + margin,
                    width,
                    height,
                },
                text,
            })
        })
}

fn font(line: &label::Line) -> Font {
    if line.name {
        style::BOLD
    } else {
        Font::DEFAULT
    }
}

/// How wide the canvas writes `line`.
fn width(line: &label::Line) -> f32 {
    type Paragraph = <Renderer as advanced::text::Renderer>::Paragraph;
    let written = canvas::Text::default();
    Paragraph::with_text(advanced::Text {
        content: line.text.as_str(),
        bounds: Size::INFINITE,
        size: line.size.into(),
        line_height: written.line_height,
        font: font(line),
        align_x: written.align_x,
        align_y: written.align_y,
        shaping: written.shaping,
        wrapping: advanced::text::Wrapping::None,
    })
    .min_width()
}

/// What of the label `content` is written in `area` ([`label::fit`]).
fn fitted(area: Rectangle, content: &str) -> Vec<label::Line> {
    label::fit(content, (area.width, area.height), width)
}

/// Writes an output's label in the middle of `area`: the names in bold and the other lines
/// smaller below.
fn write_label(
    frame: &mut canvas::Frame,
    area: Rectangle,
    lines: &[label::Line],
    colors: &style::Palette,
) {
    let mut top = area.center_y() - label::height(lines) / 2.0;
    for line in lines {
        let color = if line.name {
            colors.text
        } else {
            colors.muted_on_output()
        };
        frame.fill_text(canvas::Text {
            content: line.text.clone(),
            position: Point::new(area.center_x(), top + line.room() / 2.0),
            color,
            size: line.size.into(),
            font: font(line),
            align_x: iced::widget::text::Alignment::Center,
            align_y: alignment::Vertical::Center,
            ..canvas::Text::default()
        });
        top += line.room();
    }
}

struct Canvas<'a>(&'a Editor);

// For the tests of where text goes: the label, counted in the scene's order, that the
// canvas leaves unwritten, and with it the mark of its output.
#[cfg(test)]
thread_local! {
    static UNWRITTEN: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The keys held, which the canvas has to remember between events.
#[derive(Debug, Default)]
struct Held {
    modifiers: keyboard::Modifiers,
}

impl canvas::Program<Input> for Canvas<'_> {
    type State = Held;

    fn update(
        &self,
        held: &mut Held,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<Input>> {
        // Also outside the canvas: a drag goes on there.
        let at = cursor.position().map(|p| {
            let p = p - iced::Vector::new(bounds.x, bounds.y);
            (f64::from(p.x), f64::from(p.y))
        });
        match event {
            canvas::Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                held.modifiers = *modifiers;
                None
            }
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                if cursor.is_over(bounds) =>
            {
                let canvas = (f64::from(bounds.width), f64::from(bounds.height));
                Some(Action::publish(Input::Press { at: at?, canvas }).and_capture())
            }
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. }) if self.0.drag.is_some() => {
                let snap = !held.modifiers.shift();
                Some(Action::publish(Input::Move { at: at?, snap }).and_capture())
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                if self.0.drag.is_some() =>
            {
                Some(Action::publish(Input::Release).and_capture())
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        _held: &Held,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let scene = self.0.scene((bounds.width.into(), bounds.height.into()));
        let colors = style::of(theme);
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        // One path for all dots: a fill for each would slow every frame of a drag.
        let dots = canvas::Path::new(|path| {
            for x in steps(bounds.width) {
                for y in steps(bounds.height) {
                    path.rectangle(Point::new(x, y), Size::new(DOT, DOT));
                }
            }
        });
        frame.fill(&dots, colors.grid);

        let stroke = |color, width| {
            canvas::Stroke::default()
                .with_color(color)
                .with_width(width)
        };
        for shape in &scene.boxes {
            let fill = if shape.selected || shape.dragged {
                colors.tint
            } else {
                colors.output
            };
            let path = rounded(shape.area, style::RADIUS);
            frame.fill(&path, fill);
            if shape.selected {
                frame.stroke(&path, stroke(colors.accent, 3.0));
                if shape.flagged {
                    // Inside the selection's own line: neither hides the other.
                    let inner = rounded(inset(shape.area, 3.5), style::RADIUS - 2.0);
                    frame.stroke(&inner, stroke(colors.danger, 2.0));
                }
            } else if shape.flagged {
                frame.stroke(&path, stroke(colors.danger, 2.0));
            } else {
                frame.stroke(&path, stroke(colors.output_line, 1.5));
            }
        }
        for &area in &scene.overlaps {
            let path = rounded(area, 0.0);
            frame.fill(&path, colors.overlap());
            frame.stroke(&path, stroke(colors.danger, 1.5));
        }
        for &(from, to) in &scene.gaps {
            frame.stroke(&canvas::Path::line(from, to), stroke(colors.danger, 3.0));
            for end in [from, to] {
                frame.fill(&canvas::Path::circle(end, 4.0), colors.danger);
            }
        }
        // Last, so that no output hides a name or the mark of the primary one.
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut labels: Vec<_> = scene
            .labels
            .iter()
            .map(|(area, content)| (*area, fitted(*area, content)))
            .collect();
        #[cfg(test)]
        if let Some(unwritten) = UNWRITTEN.get() {
            labels[unwritten].1.clear();
        }
        for (area, lines) in &labels {
            write_label(&mut frame, *area, lines, colors);
        }
        for shape in scene.boxes.iter().filter(|shape| shape.primary) {
            let written = labels.iter().find(|(area, _)| *area == shape.area);
            let lines = written.map_or(&[][..], |(_, lines)| lines);
            // A box too small to say which output it is says nothing else either.
            if lines.is_empty() {
                continue;
            }
            let height = label::height(lines);
            let Some(Badge { area: badge, text }) = badge(shape.area, height) else {
                continue;
            };
            frame.fill(&rounded(badge, badge.height / 2.0), colors.accent_fill);
            frame.fill_text(canvas::Text {
                content: "Primary".to_owned(),
                position: badge.center(),
                color: colors.on_accent,
                size: text.into(),
                align_x: iced::widget::text::Alignment::Center,
                align_y: alignment::Vertical::Center,
                ..canvas::Text::default()
            });
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        _held: &Held,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if self.0.drag.is_some() {
            return mouse::Interaction::Grabbing;
        }
        let Some(at) = cursor.position_in(bounds) else {
            return mouse::Interaction::default();
        };
        let (_, rects) = self.0.placed();
        let view = Viewport::fit(&rects, (bounds.width.into(), bounds.height.into()));
        match hit(&rects, view.point_to_screen((at.x.into(), at.y.into()))) {
            Some(_) => mouse::Interaction::Grab,
            None => mouse::Interaction::default(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
