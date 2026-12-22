//! The tray icon: two monitors side by side, drawn by hand on the pixel grid once for each
//! of four sizes (R-TRAY-3). A bitmap scaled to another size blurs its strokes, so the size
//! is chosen by the room the bar gives and each size has its own drawing.
//!
//! A drawing is the left half of the icon, one string a row, and the right half is its
//! mirror image. `#` is the foreground colour, `o` a softened corner or cut edge, `,` the
//! faint glass of a screen, `.` nothing: the background is transparent.

use tiny_skia::{Pixmap, PremultipliedColorU8};

/// The sizes there are drawings for, smallest first.
pub const SIZES: [u32; 4] = [16, 22, 24, 32];

const SOLID: u8 = 255;
const SOFT: u8 = 170;
const GLASS: u8 = 56;

/// 7 wide screens with a 1 pixel stroke.
const AT_16: &[&str] = &[
    "o#####o.", "#,,,,,#.", "#,,,,,#.", "#,,,,,#.", "#,,,,,#.", "#,,,,,#.", "#,,,,,#.", "o#####o.",
    "...#....", ".#####..",
];

/// 10 wide screens, 1 pixel stroke, no margin.
const AT_22: &[&str] = &[
    "o########o.",
    "#,,,,,,,,#.",
    "#,,,,,,,,#.",
    "#,,,,,,,,#.",
    "#,,,,,,,,#.",
    "#,,,,,,,,#.",
    "#,,,,,,,,#.",
    "#,,,,,,,,#.",
    "o########o.",
    "....##.....",
    "....##.....",
    "..######...",
];

/// 10 wide screens, a pixel of margin, a taller screen than at 22.
const AT_24: &[&str] = &[
    ".o########o.",
    ".#,,,,,,,,#.",
    ".#,,,,,,,,#.",
    ".#,,,,,,,,#.",
    ".#,,,,,,,,#.",
    ".#,,,,,,,,#.",
    ".#,,,,,,,,#.",
    ".#,,,,,,,,#.",
    ".#,,,,,,,,#.",
    ".o########o.",
    ".....##.....",
    ".....##.....",
    "...######...",
];

/// 14 wide screens with a 2 pixel stroke.
const AT_32: &[&str] = &[
    "o############o..",
    "##############..",
    "##,,,,,,,,,,##..",
    "##,,,,,,,,,,##..",
    "##,,,,,,,,,,##..",
    "##,,,,,,,,,,##..",
    "##,,,,,,,,,,##..",
    "##,,,,,,,,,,##..",
    "##,,,,,,,,,,##..",
    "##,,,,,,,,,,##..",
    "##############..",
    "o############o..",
    ".....####.......",
    ".....####.......",
    "...o######o.....",
    "...########.....",
];

/// The size of the drawing for `room` pixels, the height of the icon the bar gives (the
/// width, when that is less): the largest size that fits, and the smallest when none does.
pub fn size_for(room: u32) -> u32 {
    SIZES
        .into_iter()
        .rev()
        .find(|&size| size <= room)
        .unwrap_or(SIZES[0])
}

/// The left half of the drawing of `size`.
pub fn drawing(size: u32) -> &'static [&'static str] {
    match size {
        16 => AT_16,
        22 => AT_22,
        24 => AT_24,
        _ => AT_32,
    }
}

/// Glass columns of the 16 wide drawing given up, as mirrored pairs, when a window is
/// narrower. An odd shortfall first takes the second column of the gap between the monitors.
/// The outer strokes and the stand stem (columns 3 and 12) are never given up.
const SPARE_COLUMNS: [(usize, usize); 4] = [(2, 13), (4, 11), (5, 10), (1, 14)];
/// Glass rows of the 16 drawing given up, from the middle outwards, when a window is lower.
const SPARE_ROWS: [(usize, usize); 3] = [(4, 3), (5, 2), (6, 1)];

/// The columns and rows of the drawing of `size` that fit a window of `width` by `height`.
/// A window smaller than the 16 drawing loses glass, not edges, so both monitors keep their
/// four strokes and the picture stays symmetrical. Below 7 columns or 4 rows the drawing is
/// cut at the edges.
fn kept(size: u32, width: u32, height: u32) -> (Vec<usize>, Vec<usize>) {
    let rows = drawing(size).len();
    let size = size as usize;
    let mut columns: Vec<usize> = (0..size).collect();
    let mut lines: Vec<usize> = (0..rows).collect();
    if size == SIZES[0] as usize {
        let cut = size.saturating_sub(width as usize);
        if cut % 2 == 1 {
            columns.retain(|&c| c != 8);
        }
        let pairs = &SPARE_COLUMNS[..(cut / 2).min(4)];
        columns.retain(|&c| !pairs.iter().any(|&(l, r)| c == l || c == r));
        let cut = rows.saturating_sub(height as usize).min(6);
        let gone: Vec<usize> = SPARE_ROWS
            .iter()
            .flat_map(|&(a, b)| [a, b])
            .take(cut)
            .collect();
        lines.retain(|r| !gone.contains(r));
    }
    (columns, lines)
}

/// The icon in a window of `width` by `height` pixels: the drawing for the room the window
/// gives, in the middle, in `colour` over a transparent background. The pixels are
/// premultiplied.
pub fn icon(width: u32, height: u32, colour: [u8; 3]) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(width, height)?;
    let size = size_for(width.min(height));
    let rows = drawing(size);
    let (columns, lines) = kept(size, width, height);
    // A window smaller than the drawing can be made does show its middle.
    let left = (i64::from(width) - columns.len() as i64) / 2;
    let top = (i64::from(height) - lines.len() as i64) / 2;
    for (ny, &y) in lines.iter().enumerate() {
        for (nx, &x) in columns.iter().enumerate() {
            let mark = rows[y].as_bytes()[x.min(size as usize - 1 - x)];
            let alpha = match mark {
                b'#' => SOLID,
                b'o' => SOFT,
                b',' => GLASS,
                _ => continue,
            };
            let at = (left + nx as i64, top + ny as i64);
            if let (Ok(px), Ok(py)) = (u32::try_from(at.0), u32::try_from(at.1))
                && px < width
                && py < height
            {
                pixmap.pixels_mut()[(py * width + px) as usize] = premultiplied(colour, alpha);
            }
        }
    }
    Some(pixmap)
}

fn premultiplied(colour: [u8; 3], alpha: u8) -> PremultipliedColorU8 {
    let part = |c: u8| ((u32::from(c) * u32::from(alpha) + 127) / 255) as u8;
    let [r, g, b] = colour;
    PremultipliedColorU8::from_rgba(part(r), part(g), part(b), alpha)
        .unwrap_or(PremultipliedColorU8::TRANSPARENT)
}
