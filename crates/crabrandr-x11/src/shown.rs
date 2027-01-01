//! What the server has for each CRTC when it refuses a screen size, and what that says about
//! the refusal.
//!
//! `RRSetScreenSize` answers `BadMatch` in two cases: an enabled CRTC reaches past the new
//! size, or the driver could not resize. The answer does not tell which. So the executor reads
//! the CRTCs back at that moment ([`Sender::read_back`](crate::exec::Sender::read_back)), and
//! the log names each lit one with its place, whether it fits, and where it differs from what
//! was sent.
//!
//! How the server measures a CRTC there depends on its version ([`SizeCheck`]). Up to xserver
//! 21.1 it is the bare mode, turned as the CRTC is rotated but without its transform: an output
//! scaled below 1 counts with more than it covers, so it can fit the screen by its footprint and
//! still be refused. From xorg-server 26.1 on it is the whole transform, with the position
//! counted twice: an output that is not at 0,0 can fit and still be refused.

use crabrandr_core::model::ConnectorName;
use x11rb::protocol::randr::Rotation;

use crate::exec::Expected;
use crate::size_check::{SizeCheck, counted_reach};
use crate::state::{CrtcInfo, RandrState};
use crate::translate::core_mode;

/// The state read back, with what a [`RandrState`] does not hold.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    pub state: RandrState,
    /// The lit CRTCs with a panning area.
    pub panning: Vec<Panning>,
}

/// The total panning area of a CRTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panning {
    pub crtc: u32,
    pub left: u16,
    pub top: u16,
    pub width: u16,
    pub height: u16,
}

/// The right and bottom edge of `crtc` as `RRSetScreenSize` measures it: by its mode and
/// rotation, without its transform.
pub(crate) fn bare_reach(state: &RandrState, crtc: &CrtcInfo) -> (i32, i32) {
    let (width, height) = state
        .modes
        .iter()
        .find(|mode| mode.id == crtc.mode)
        .map_or((crtc.width, crtc.height), |mode| (mode.width, mode.height));
    let turned = crtc.rotation & u16::from(Rotation::ROTATE90 | Rotation::ROTATE270) != 0;
    let (width, height) = if turned {
        (height, width)
    } else {
        (width, height)
    };
    (
        i32::from(crtc.x) + i32::from(width),
        i32::from(crtc.y) + i32::from(height),
    )
}

/// The right and bottom edge of `crtc` as it is on the screen.
fn reach(crtc: &CrtcInfo) -> (i32, i32) {
    (
        i32::from(crtc.x) + i32::from(crtc.width),
        i32::from(crtc.y) + i32::from(crtc.height),
    )
}

/// How far a server that counts positions twice takes `crtc` to reach.
fn counted(state: &RandrState, crtc: &CrtcInfo) -> (i32, i32) {
    let mode = state
        .mode_size(crtc.mode)
        .unwrap_or((crtc.width, crtc.height));
    let (right, bottom) = counted_reach(mode, (crtc.x, crtc.y), crtc.rotation, &crtc.transform);
    (right.into(), bottom.into())
}

fn within((right, bottom): (i32, i32), width: u16, height: u16) -> bool {
    right <= i32::from(width) && bottom <= i32::from(height)
}

/// Whether every lit CRTC is within `width`x`height`, however it is measured, but one is not
/// for a server that counts positions twice.
pub(crate) fn past_only_as_counted(state: &RandrState, width: u16, height: u16) -> bool {
    let lit = || state.crtcs.iter().filter(|crtc| crtc.mode != 0);
    lit().all(|crtc| {
        within(reach(crtc), width, height) && within(bare_reach(state, crtc), width, height)
    }) && lit().any(|crtc| !within(counted(state, crtc), width, height))
}

/// The log line on a refused screen size of `width`x`height`: every lit CRTC the server has,
/// compared with what it was sent (`expected`), and why it refused, as far as its way to
/// `check` a size tells.
pub(crate) fn explain(
    shown: Option<&Shown>,
    expected: &[Expected],
    width: u16,
    height: u16,
    check: SizeCheck,
) -> String {
    let Some(Shown { state, panning }) = shown else {
        return "the CRTCs could not be read back".to_owned();
    };
    let mut crtcs = Vec::new();
    let mut past = Vec::new();
    let mut counted_past = Vec::new();
    let mut differ = false;
    for crtc in state.crtcs.iter().filter(|crtc| crtc.mode != 0) {
        let names = outputs(state, crtc);
        let edges = match check {
            SizeCheck::CountsTwice => reach(crtc),
            SizeCheck::Sound | SizeCheck::Unknown => bare_reach(state, crtc),
        };
        let (right, bottom) = edges;
        let fits = within(edges, width, height);
        let mut line = format!(
            "{names} on CRTC {}: {}, position {},{}",
            crtc.id,
            mode(state, crtc.mode),
            crtc.x,
            crtc.y
        );
        line += &turned(crtc.rotation);
        if crtc.transform != CrtcInfo::IDENTITY {
            let factor = |entry: i32| f64::from(entry) / f64::from(1 << 16);
            line += &format!(
                ", scaled {}x{}",
                factor(crtc.transform[0]),
                factor(crtc.transform[4])
            );
        }
        if let Some(area) = panning.iter().find(|area| area.crtc == crtc.id) {
            line += &format!(
                ", panning {}x{}+{}+{}",
                area.width, area.height, area.left, area.top
            );
        }
        line += &format!(
            ", reaches {right},{bottom}, {}",
            if fits { "fits" } else { "does not fit" }
        );
        let sent = expected.iter().find(|sent| sent.config.crtc == crtc.id);
        if let Some(difference) = difference(state, crtc, sent) {
            differ = true;
            line += &format!(" ({difference})");
        }
        if !fits {
            past.push(format!("{names} on CRTC {}", crtc.id));
        }
        let (right, bottom) = counted(state, crtc);
        if check == SizeCheck::CountsTwice && !within((right, bottom), width, height) {
            counted_past.push(format!(
                "{names} on CRTC {} counted to {right},{bottom}",
                crtc.id
            ));
        }
        crtcs.push(line);
    }
    for sent in expected {
        let lit = |crtc: &CrtcInfo| crtc.id == sent.config.crtc && crtc.mode != 0;
        if !state.crtcs.iter().any(lit) {
            differ = true;
            crtcs.push(format!("CRTC {}: off (but sent lit)", sent.config.crtc));
        }
    }
    let lit = if crtcs.is_empty() {
        "none".to_owned()
    } else {
        crtcs.join("; ")
    };
    let cause = if !past.is_empty() {
        format!("past the new size: {}", past.join(", "))
    } else if !counted_past.is_empty() {
        format!(
            "every lit CRTC fits, but this X server counts positions twice: {}",
            counted_past.join(", ")
        )
    } else {
        "every lit CRTC fits, so the driver could not resize".to_owned()
    };
    let as_sent = if differ {
        "the server does not have what it was sent"
    } else {
        "the server has what it was sent"
    };
    format!("lit CRTCs at {width}x{height}: {lit}. {cause}; {as_sent}")
}

/// Where `crtc` is not as it was sent, or `None`.
fn difference(state: &RandrState, crtc: &CrtcInfo, sent: Option<&Expected>) -> Option<String> {
    let Some(Expected { config, transform }) = sent else {
        return Some("but sent off".to_owned());
    };
    let mut differs = Vec::new();
    if (crtc.x, crtc.y) != (config.x, config.y) {
        differs.push(format!("position {},{}", config.x, config.y));
    }
    if crtc.mode != config.mode {
        differs.push(mode(state, config.mode));
    }
    if crtc.rotation != config.rotation {
        differs.push(format!("rotation bits {:#x}", config.rotation));
    }
    if crtc.transform != *transform {
        differs.push(format!("transform {transform:?}"));
    }
    let on_it = |id: &u32| {
        state
            .outputs
            .iter()
            .any(|output| output.id == *id && output.crtc == crtc.id)
    };
    let count = state
        .outputs
        .iter()
        .filter(|output| output.crtc == crtc.id)
        .count();
    if count != config.outputs.len() || !config.outputs.iter().all(on_it) {
        differs.push(format!("outputs {:?}", config.outputs));
    }
    (!differs.is_empty()).then(|| format!("but sent {}", differs.join(", ")))
}

fn outputs(state: &RandrState, crtc: &CrtcInfo) -> String {
    let names: Vec<_> = state
        .outputs
        .iter()
        .filter(|output| output.crtc == crtc.id)
        .map(|output| ConnectorName::new(String::from_utf8_lossy(&output.name)).to_string())
        .collect();
    if names.is_empty() {
        "no output".to_owned()
    } else {
        names.join("+")
    }
}

/// "2560x1440 59.951 Hz".
pub(crate) fn mode(state: &RandrState, id: u32) -> String {
    let Some(info) = state.modes.iter().find(|mode| mode.id == id) else {
        return format!("mode {id}");
    };
    let mode = core_mode(info);
    let scan = if mode.interlaced { "i" } else { "" };
    let rate = match mode.refresh {
        Some(rate) => format!("{} Hz", rate.hz()),
        None => "unknown rate".to_owned(),
    };
    format!("{}x{}{scan} {rate}", mode.width, mode.height)
}

/// ", rotated left, mirrored x", or nothing.
fn turned(rotation: u16) -> String {
    let has = |bit: Rotation| rotation & u16::from(bit) != 0;
    [
        (Rotation::ROTATE90, ", rotated left"),
        (Rotation::ROTATE180, ", inverted"),
        (Rotation::ROTATE270, ", rotated right"),
        (Rotation::REFLECT_X, ", mirrored x"),
        (Rotation::REFLECT_Y, ", mirrored y"),
    ]
    .into_iter()
    .filter(|(bit, _)| has(*bit))
    .map(|(_, text)| text)
    .collect()
}
