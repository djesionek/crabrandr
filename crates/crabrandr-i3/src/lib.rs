//! i3 integration: implements the core's `WmIntegration` trait on the i3 IPC by
//! reporting workspace and window state, delivering events, and executing the
//! commands the core planned.
//!
//! This module layer is the IPC client: a blocking [`Client`] for `RUN_COMMAND`,
//! `GET_TREE`, `GET_WORKSPACES` and `GET_OUTPUTS`, and a [`Subscription`] that owns a
//! second connection and thread and survives i3 restarting in place. No async runtime.

mod client;
mod error;
mod frame;
mod subscription;
mod types;
mod wm;

pub use client::{Client, DEFAULT_TIMEOUT, socket_path};
pub use error::{Error, Result};
pub use subscription::Subscription;
pub use types::{
    CommandOutcome, Event, EventKind, Node, Output, Rect, WindowProperties, Workspace,
};
pub use wm::I3Wm;
