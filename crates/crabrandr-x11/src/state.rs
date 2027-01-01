//! The RandR state as plain data: the parts of the server's replies that
//! [`translate`](crate::translate) turns into core outputs.
//!
//! The values keep their wire form (ids, bit masks, 16.16 fixed point), so a state can be
//! built by hand in a test or recorded from a server without interpreting it first.
//! [`dump`](crate::dump) writes and reads them as JSON.

use serde::{Deserialize, Serialize};

use crate::dump::{hex, text};

/// Everything one query reads from the RandR extension of a screen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RandrState {
    /// Every output of the screen, in the order the server lists them.
    pub outputs: Vec<OutputInfo>,
    /// Every CRTC of the screen.
    pub crtcs: Vec<CrtcInfo>,
    /// Every mode of the screen; outputs and CRTCs refer to them by id.
    pub modes: Vec<ModeInfo>,
    /// The primary output's id, or 0 for none.
    pub primary: u32,
}

impl RandrState {
    /// Width and height of the mode `id`, before any rotation; `None` if it is not listed.
    pub(crate) fn mode_size(&self, id: u32) -> Option<(u16, u16)> {
        let mode = self.modes.iter().find(|mode| mode.id == id)?;
        Some((mode.width, mode.height))
    }
}

/// One mode from the screen resources, with the timings its refresh rate follows from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeInfo {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    /// Pixel clock in hertz.
    pub dot_clock: u32,
    /// Pixels per line, blanking included.
    pub htotal: u16,
    /// Lines per frame, blanking included.
    pub vtotal: u16,
    /// RandR mode flags (`Interlace`, `DoubleScan`, sync polarities, …) as a bit mask.
    pub flags: u32,
}

/// One output, as `RRGetOutputInfo` and its EDID property describe it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputInfo {
    pub id: u32,
    /// The connector name, such as `DP-2`, as the server sends it.
    #[serde(with = "text")]
    pub name: Vec<u8>,
    /// RandR connection state: 0 connected, 1 disconnected, 2 unknown.
    pub connection: u8,
    /// The CRTC driving the output, or 0 if none does.
    pub crtc: u32,
    /// Ids of the modes the output offers.
    pub modes: Vec<u32>,
    /// How many of [`modes`](Self::modes), from the start, the monitor prefers.
    pub num_preferred: u16,
    /// Ids of the CRTCs that can drive the output.
    pub crtcs: Vec<u32>,
    /// Ids of the outputs that can share a CRTC with this one.
    pub clones: Vec<u32>,
    /// The output's `EDID` property, or `None` if it has none.
    pub edid: Option<Property>,
}

/// The value of an output property.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Property {
    /// The atom of the value's type, such as `INTEGER`.
    pub type_atom: u32,
    /// Bits per item: 8, 16 or 32.
    pub format: u8,
    /// The value as the server sends it.
    #[serde(with = "hex")]
    pub data: Vec<u8>,
}

/// One CRTC, as `RRGetCrtcInfo` and `RRGetCrtcTransform` describe it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrtcInfo {
    pub id: u32,
    pub x: i16,
    pub y: i16,
    /// The part of the screen the CRTC shows: its mode after rotation and transform, or 0
    /// when it is off.
    pub width: u16,
    pub height: u16,
    /// The mode the CRTC shows, or 0 if it is off.
    pub mode: u32,
    /// RandR rotation and reflection bits (`Rotate_0` … `Reflect_Y`).
    pub rotation: u16,
    /// The rotation and reflection bits the CRTC supports.
    pub rotations: u16,
    /// The current transform, row by row, in 16.16 fixed point.
    pub transform: [i32; 9],
    /// The Render filter of the current transform, such as `bilinear`; empty when no
    /// client has set one. Empty too in a format-3 dump written before the field existed.
    #[serde(default, with = "text")]
    pub filter: Vec<u8>,
    /// The filter's parameters, in 16.16 fixed point; most filters take none.
    #[serde(default)]
    pub filter_params: Vec<i32>,
    /// Whether the CRTC supports transforms; one that does not refuses even the identity.
    pub transforms: bool,
}

impl CrtcInfo {
    /// The identity transform: no scaling.
    pub const IDENTITY: [i32; 9] = [1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 16];
}

/// The size of the screen and the range it may take, as `RRGetScreenSizeRange` and the
/// root window report them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenInfo {
    /// The current size in pixels.
    pub width: u16,
    pub height: u16,
    /// The current physical size in millimetres, or 0 when unknown.
    pub width_mm: u32,
    pub height_mm: u32,
    pub min_width: u16,
    pub min_height: u16,
    pub max_width: u16,
    pub max_height: u16,
}
