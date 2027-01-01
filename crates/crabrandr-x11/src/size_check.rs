//! How the server checks a new screen size against the CRTCs that are lit (R-X11-3).
//!
//! `RRSetScreenSize` answers `BadMatch` when a lit CRTC reaches past the new size. Up to
//! xorg-server 21.1 the server takes the position of the CRTC and adds its mode, turned as the
//! CRTC is rotated. Upstream commit 4165516a ("randr: do full transform when checking
//! SetScreenSize size", 2026-02-14) made it take the mode's box at the position of the CRTC
//! through the CRTC's whole transform. That transform holds the position already, so the
//! position counts twice, and the rotation turns the box about the wrong point: an output of
//! 2560x1440 at 1920,0 is taken to reach 6400, not 4480, and a screen of 5920 is refused.
//! [`counted_reach`] is that calculation.

use x11rb::protocol::randr::Rotation;

/// The vendor in the connection setup of a server built from the X.Org sources.
const VENDOR: &[u8] = b"The X.Org Foundation";

/// The release number in the connection setup for version `major.minor.patch`; a fourth part of
/// the version is not in it.
const fn release(major: u32, minor: u32, patch: u32) -> u32 {
    10_000_000 + major * 100_000 + minor * 1000 + patch
}

/// The first release with the commit: the candidates 26.0.99.901 to 26.0.99.904, which share
/// this number. There is no 26.0.
const FIRST_COUNTING_TWICE: u32 = release(26, 0, 99);
/// The last release read that has it.
const LAST_COUNTING_TWICE: u32 = release(26, 1, 0);
/// The development version the commit was made in: builds before and after it have this number.
const DEVELOPMENT: u32 = release(21, 1, 99);

/// What is known of how a server checks a new screen size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SizeCheck {
    /// By what each lit CRTC reaches.
    #[default]
    Sound,
    /// By [`counted_reach`].
    CountsTwice,
    /// One of the two. A refusal tells.
    Unknown,
}

impl SizeCheck {
    /// The check of the server that gives `vendor` and `release` in the connection setup.
    pub fn of(vendor: &[u8], release: u32) -> Self {
        match release {
            FIRST_COUNTING_TWICE..=LAST_COUNTING_TWICE if vendor == VENDOR => Self::CountsTwice,
            DEVELOPMENT | FIRST_COUNTING_TWICE.. => Self::Unknown,
            _ => Self::Sound,
        }
    }
}

/// The right and bottom edge up to which a server with upstream commit 4165516a counts a CRTC
/// that shows a mode of `width`x`height` at `position`, with the `rotation` bits and the
/// client's `transform`. It refuses a screen size smaller than that.
///
/// The steps are those of the server, the cut to 16 bits included.
pub fn counted_reach(
    (width, height): (u16, u16),
    (x, y): (i16, i16),
    rotation: u16,
    transform: &[i32; 9],
) -> (i16, i16) {
    let has = |bit: Rotation| rotation & u16::from(bit) != 0;
    let (w, h) = (f64::from(width), f64::from(height));
    // The CRTC's transform: where a point of the mode is on the screen.
    let (rotated, (turned_w, turned_h)) = if has(Rotation::ROTATE90) {
        ([[0.0, -1.0, h], [1.0, 0.0, 0.0]], (h, w))
    } else if has(Rotation::ROTATE180) {
        ([[-1.0, 0.0, w], [0.0, -1.0, h]], (w, h))
    } else if has(Rotation::ROTATE270) {
        ([[0.0, 1.0, 0.0], [-1.0, 0.0, w]], (h, w))
    } else {
        ([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], (w, h))
    };
    let client = transform.map(|entry| f64::from(entry) / f64::from(1 << 16));
    let on_screen = |(px, py): (f64, f64)| {
        let [mut sx, mut sy] = rotated.map(|[a, b, c]| a * px + b * py + c);
        if has(Rotation::REFLECT_X) {
            sx = turned_w - sx;
        }
        if has(Rotation::REFLECT_Y) {
            sy = turned_h - sy;
        }
        let row = |at: usize| client[at] * sx + client[at + 1] * sy + client[at + 2];
        let depth = row(6);
        (
            (row(0) + f64::from(x) * depth) / depth,
            (row(3) + f64::from(y) * depth) / depth,
        )
    };

    // The box it is given starts at the position, not at 0,0.
    let cut = |edge: i32| edge as i16;
    let (left, top) = (f64::from(x), f64::from(y));
    let right = f64::from(cut(i32::from(x) + i32::from(width)));
    let bottom = f64::from(cut(i32::from(y) + i32::from(height)));
    let corners = [(left, top), (right, top), (right, bottom), (left, bottom)]
        .map(on_screen)
        .map(|(px, py)| (px.ceil() as i32, py.ceil() as i32));
    let (first, rest) = (corners[0], &corners[1..]);
    rest.iter()
        .fold((cut(first.0), cut(first.1)), |(right, bottom), corner| {
            let further = |edge: i16, other: i32| match other > i32::from(edge) {
                true => cut(other),
                false => edge,
            };
            (further(right, corner.0), further(bottom, corner.1))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: f64 = 65536.0;

    /// What the server's own code gives: `pixman_f_transform_bounds` on the transform of
    /// `RRTransformCompute`, compiled from the sources of xorg-server 26.1.0 and pixman.
    /// Mode, position, rotation bits, scale, reach.
    type Case = ((u16, u16), (i16, i16), u16, (f64, f64), (i16, i16));
    const SERVER: [Case; 26] = [
        // The refusals that were seen, at 5920x2560, 5120x1440 and 4000x2560 ...
        ((2560, 1440), (1920, 0), 0x1, (1.0, 1.0), (6400, 1440)),
        ((2560, 1440), (2560, 0), 0x1, (1.0, 1.0), (7680, 1440)),
        ((2560, 1440), (2560, 0), 0x2, (1.0, 1.0), (4000, 5120)),
        // ... what stays lit beside the last, and the panel alone.
        ((2560, 1440), (0, 560), 0x1, (1.0, 1.0), (2560, 2560)),
        ((1920, 1080), (0, 0), 0x1, (1.0, 1.0), (1920, 1080)),
        // Every rotation with every reflection.
        ((2560, 1440), (1920, 300), 0x1, (1.0, 1.0), (6400, 2040)),
        ((2560, 1440), (1920, 300), 0x11, (1.0, 1.0), (2560, 2040)),
        ((2560, 1440), (1920, 300), 0x21, (1.0, 1.0), (6400, 1440)),
        ((2560, 1440), (1920, 300), 0x31, (1.0, 1.0), (2560, 1440)),
        ((2560, 1440), (1920, 300), 0x2, (1.0, 1.0), (3060, 4780)),
        ((2560, 1440), (1920, 300), 0x12, (1.0, 1.0), (3660, 4780)),
        ((2560, 1440), (1920, 300), 0x22, (1.0, 1.0), (3060, 940)),
        ((2560, 1440), (1920, 300), 0x32, (1.0, 1.0), (3660, 940)),
        ((2560, 1440), (1920, 300), 0x4, (1.0, 1.0), (2560, 1440)),
        ((2560, 1440), (1920, 300), 0x14, (1.0, 1.0), (6400, 1440)),
        ((2560, 1440), (1920, 300), 0x24, (1.0, 1.0), (2560, 2040)),
        ((2560, 1440), (1920, 300), 0x34, (1.0, 1.0), (6400, 2040)),
        ((2560, 1440), (1920, 300), 0x8, (1.0, 1.0), (3660, 940)),
        ((2560, 1440), (1920, 300), 0x18, (1.0, 1.0), (3060, 940)),
        ((2560, 1440), (1920, 300), 0x28, (1.0, 1.0), (3660, 4780)),
        ((2560, 1440), (1920, 300), 0x38, (1.0, 1.0), (3060, 4780)),
        // Scales.
        ((2560, 1440), (1920, 300), 0x1, (1.5, 0.5), (8640, 1170)),
        ((2560, 1440), (1920, 300), 0x2, (1.5, 0.5), (3630, 2540)),
        ((1920, 1080), (0, 0), 0x1, (1.25, 1.25), (2400, 1350)),
        ((1366, 768), (101, 7), 0x1, (1.1, 1.1), (1715, 860)),
        ((2560, 1440), (16000, 0), 0x1, (0.5, 1.0), (25280, 1440)),
    ];

    #[test]
    fn a_crtc_is_counted_as_far_as_the_server_counts_it() {
        for (mode, position, rotation, (sx, sy), reach) in SERVER {
            let fixed = |factor: f64| (factor * ONE).round() as i32;
            let transform = [fixed(sx), 0, 0, 0, fixed(sy), 0, 0, 0, fixed(1.0)];
            assert_eq!(
                counted_reach(mode, position, rotation, &transform),
                reach,
                "{mode:?} at {position:?}, {rotation:#x}, scaled {sx}x{sy}"
            );
        }
    }

    #[test]
    fn a_reach_beyond_16_bits_wraps_as_in_the_server() {
        // 2 * 16000 + 2560 = 34560, which the server holds in 16 bits with a sign. The corner
        // it compares last is the left one, at 32000.
        let identity = crate::state::CrtcInfo::IDENTITY;
        assert_eq!(
            counted_reach((2560, 1440), (16000, 0), 1, &identity),
            (32000, 1440)
        );
    }

    #[test]
    fn the_server_is_told_by_vendor_and_release() {
        use SizeCheck::*;
        for (release, check) in [
            (12_013_000, Sound),       // 1.20.13
            (12_101_022, Sound),       // 21.1.22
            (12_101_026, Sound),       // 21.1.26
            (12_101_099, Unknown),     // 21.1.99.1, development
            (12_401_015, Sound),       // Xwayland 24.1.15
            (12_600_099, CountsTwice), // 26.0.99.901 to 26.0.99.904
            (12_601_000, CountsTwice), // 26.1.0
            (12_601_001, Unknown),     // not released when this was written
            (12_601_099, Unknown),     // 26.1.99.1, development
            (12_700_000, Unknown),
        ] {
            assert_eq!(SizeCheck::of(VENDOR, release), check, "{release}");
        }
        // Another vendor's numbers promise nothing.
        assert_eq!(SizeCheck::of(b"Another", 12_601_000), Unknown);
        assert_eq!(SizeCheck::of(b"Another", 12_101_022), Sound);
    }
}
