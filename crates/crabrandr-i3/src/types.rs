//! Typed replies and events. Unknown JSON fields are ignored, so newer i3 versions and
//! sway keep parsing.

use serde::Deserialize;

/// A rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// X11 window properties (`window_properties` of a tree node).
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct WindowProperties {
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub instance: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub transient_for: Option<u32>,
}

/// One container of the layout tree (`GET_TREE`, also inside window and workspace events).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Node {
    /// The i3 container id; changes when i3 restarts.
    pub id: i64,
    #[serde(default)]
    pub name: Option<String>,
    /// `root`, `output`, `con`, `floating_con`, `workspace` or `dockarea`.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub layout: String,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub rect: Rect,
    #[serde(default)]
    pub window_rect: Rect,
    #[serde(default)]
    pub urgent: bool,
    #[serde(default)]
    pub focused: bool,
    /// Child ids in focus order.
    #[serde(default)]
    pub focus: Vec<i64>,
    /// The X11 window id, for containers that hold a window.
    #[serde(default)]
    pub window: Option<u32>,
    #[serde(default)]
    pub window_properties: Option<WindowProperties>,
    #[serde(default)]
    pub nodes: Vec<Node>,
    #[serde(default)]
    pub floating_nodes: Vec<Node>,
}

impl Node {
    /// This node and all descendants, tiled and floating, depth first.
    pub fn descendants(&self) -> Vec<&Node> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect<'a>(&'a self, out: &mut Vec<&'a Node>) {
        out.push(self);
        for child in self.nodes.iter().chain(&self.floating_nodes) {
            child.collect(out);
        }
    }
}

/// One entry of `GET_WORKSPACES`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Workspace {
    #[serde(default)]
    pub id: Option<i64>,
    /// The workspace number, `-1` for a named workspace without a number.
    pub num: i32,
    pub name: String,
    pub visible: bool,
    pub focused: bool,
    pub urgent: bool,
    pub rect: Rect,
    pub output: String,
}

/// One entry of `GET_OUTPUTS`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Output {
    pub name: String,
    pub active: bool,
    #[serde(default)]
    pub primary: bool,
    /// The workspace shown on this output, if any.
    #[serde(default)]
    pub current_workspace: Option<String>,
    pub rect: Rect,
}

/// The reply to `GET_CONFIG`: the configuration i3 loaded last.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Config {
    /// The text of the main file as it is on disk.
    pub config: String,
    /// Every file that was loaded, the main one first. Empty before i3 4.20.
    #[serde(default)]
    pub included_configs: Vec<IncludedConfig>,
}

/// One file of [`Config`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IncludedConfig {
    /// Its text with the variables (`set $name value`) put in.
    pub variable_replaced_contents: String,
}

/// The outcome of one command of a `RUN_COMMAND` message.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CommandOutcome {
    pub success: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub parse_error: bool,
}

/// An event type to subscribe to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Workspace,
    Output,
    Window,
    Shutdown,
    Tick,
}

impl EventKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            EventKind::Workspace => "workspace",
            EventKind::Output => "output",
            EventKind::Window => "window",
            EventKind::Shutdown => "shutdown",
            EventKind::Tick => "tick",
        }
    }
}

#[derive(Debug, Deserialize)]
struct WorkspaceEventBody {
    change: String,
    #[serde(default)]
    current: Option<Box<Node>>,
    #[serde(default)]
    old: Option<Box<Node>>,
}

#[derive(Debug, Deserialize)]
struct ChangeBody {
    change: String,
}

#[derive(Debug, Deserialize)]
struct TickEventBody {
    #[serde(default)]
    payload: String,
}

#[derive(Debug, Deserialize)]
struct WindowEventBody {
    change: String,
    container: Box<Node>,
}

/// An event from i3, or a note about the connection.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// `change` is e.g. `focus`, `init`, `empty`, `move`, `reload`, `restored`.
    Workspace {
        change: String,
        current: Option<Box<Node>>,
        old: Option<Box<Node>>,
    },
    /// `change` is `unspecified` when RandR reported a change.
    Output { change: String },
    /// `change` is e.g. `new`, `close`, `focus`, `move`, `title`, `floating`.
    Window {
        change: String,
        container: Box<Node>,
    },
    /// i3 is going away; `change` is `restart` or `exit`.
    Shutdown { change: String },
    /// Someone sent `SEND_TICK` with this payload; i3 also sends one with an empty payload
    /// on subscribing. Everything i3 sent before the tick was sent arrives before it.
    Tick { payload: String },
    /// A subscribed event type this crate does not model.
    Other { kind: u32 },
    /// An event arrived that could not be parsed. State may have changed unseen:
    /// re-query it, as after [`Event::Reconnected`].
    Unparsed { kind: u32 },
    /// The subscription connection was lost and re-established. Events may have been
    /// missed in between: re-query the state.
    Reconnected,
}

impl Event {
    /// Parses an event message of IPC type `kind` (high bit already set by i3).
    pub fn parse(kind: u32, payload: &[u8]) -> crate::Result<Event> {
        Ok(match kind & 0x7fff_ffff {
            0 => {
                let b: WorkspaceEventBody = serde_json::from_slice(payload)?;
                Event::Workspace {
                    change: b.change,
                    current: b.current,
                    old: b.old,
                }
            }
            1 => Event::Output {
                change: serde_json::from_slice::<ChangeBody>(payload)?.change,
            },
            3 => {
                let b: WindowEventBody = serde_json::from_slice(payload)?;
                Event::Window {
                    change: b.change,
                    container: b.container,
                }
            }
            6 => Event::Shutdown {
                change: serde_json::from_slice::<ChangeBody>(payload)?.change,
            },
            7 => Event::Tick {
                payload: serde_json::from_slice::<TickEventBody>(payload)?.payload,
            },
            other => Event::Other { kind: other },
        })
    }
}
