//! The data model every other part of crabrandr speaks (SPEC §2).
//!
//! - [`Output`]: a connector as the display backend reports it (R-X11-1).
//! - [`MonitorId`]: the identity of a physical monitor, independent of its connector
//!   (R-PROF-1).
//! - [`Setup`]: the monitors connected right now, each on its connector, plus the lid state.
//! - [`Layout`]: per monitor, how it is configured. Stored by monitor identity and resolved
//!   to a [`ResolvedLayout`] keyed by connector name for a given setup (R-PROF-4).
//! - [`Profile`]: a fingerprint, the layout for it and its hooks.
//!
//! These types hold data only. Deriving a monitor identity from an EDID, computing a
//! fingerprint and reading or writing profile files are separate steps that build on them.

mod layout;
mod monitor;
mod output;
mod profile;
mod setup;

pub use layout::{Layout, LayoutError, ResolveError, ResolvedLayout};
pub use monitor::{EdidHash, MonitorId, ParseMonitorIdError};
pub use output::{
    Capabilities, Connection, ConnectorName, Edid, InvalidRefreshRate, InvalidScaleFactor, Mode,
    Orientation, Output, OutputConfig, OutputSettings, Position, Reflection, RefreshRate,
    RequestedMode, Rotation, Scale, ScaleFactor,
};
pub use profile::{Fingerprint, Hooks, Profile};
pub use setup::{LidState, Setup, SetupError};
