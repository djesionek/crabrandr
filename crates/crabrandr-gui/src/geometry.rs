//! Where outputs lie: on the X screen and on the editor's canvas (R-GUI-1). Plain
//! arithmetic on rectangles; nothing here knows about a window.
//!
//! Screen coordinates are whole pixels and may be negative while an output is being
//! dragged. [`origin`] is what brings a finished layout back to 0,0.

use crabrandr_core::model::{OutputSettings, Rotation, ScaleFactor};

/// A part of the screen, in screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

impl Rect {
    pub fn right(self) -> i64 {
        self.x + self.w
    }

    pub fn bottom(self) -> i64 {
        self.y + self.h
    }

    /// Whether the point is inside; the left and top edges count, the other two do not.
    pub fn contains(self, (x, y): (f64, f64)) -> bool {
        x >= self.x as f64
            && y >= self.y as f64
            && x < self.right() as f64
            && y < self.bottom() as f64
    }

    /// The area both cover, if it is more than an edge or a corner.
    pub fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let w = self.right().min(other.right()) - x;
        let h = self.bottom().min(other.bottom()) - y;
        (w > 0 && h > 0).then_some(Self { x, y, w, h })
    }

    /// Empty pixels between the two, across and down; 0 where their spans meet or overlap.
    fn distance(self, other: Self) -> (i64, i64) {
        (
            (other.x - self.right()).max(self.x - other.right()).max(0),
            (other.y - self.bottom())
                .max(self.y - other.bottom())
                .max(0),
        )
    }

    /// Whether the pointer can go from one to the other: they overlap or share a piece of
    /// an edge. A shared corner alone is not enough.
    fn joins(self, other: Self) -> bool {
        let across = self.right().min(other.right()) - self.x.max(other.x);
        let down = self.bottom().min(other.bottom()) - self.y.max(other.y);
        across >= 0 && down >= 0 && (across > 0 || down > 0)
    }
}

/// The screen pixels an output with these settings covers: its mode, turned by the
/// rotation, then multiplied by the scale and rounded up, as the X11 backend plans it.
pub fn footprint(settings: &OutputSettings) -> (i64, i64) {
    let (mut width, mut height) = (settings.mode.width, settings.mode.height);
    if matches!(settings.rotation, Rotation::Left | Rotation::Right) {
        (width, height) = (height, width);
    }
    let scaled = |pixels: u32, factor: ScaleFactor| {
        let fixed = u64::from(pixels) * u64::from(factor.to_fixed());
        // Below 2^47: a 32-bit size times a 31-bit factor, shifted by 16.
        fixed.div_ceil(1 << 16) as i64
    };
    (
        scaled(width, settings.scale.x),
        scaled(height, settings.scale.y),
    )
}

/// How the screen is shown on the canvas: scaled by `scale`, with the screen's 0,0 at
/// `offset`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub scale: f64,
    pub offset: (f64, f64),
}

impl Viewport {
    /// The outputs centred on a canvas of this size, as large as they can be while leaving
    /// room on every side for the widest and highest of them, so that any of them can be
    /// dragged next to any side of the others without leaving the canvas.
    pub fn fit(rects: &[Rect], (width, height): (f64, f64)) -> Self {
        let (Some(x), Some(y)) = (
            rects.iter().map(|r| r.x).min(),
            rects.iter().map(|r| r.y).min(),
        ) else {
            return Self {
                scale: 1.0,
                offset: (0.0, 0.0),
            };
        };
        let largest = |f: fn(&Rect) -> i64| rects.iter().map(f).max().unwrap_or(0);
        let (right, bottom) = (largest(|r| r.right()), largest(|r| r.bottom()));
        let across = (right - x + 2 * largest(|r| r.w)).max(1) as f64;
        let down = (bottom - y + 2 * largest(|r| r.h)).max(1) as f64;
        // Never 0, so that a canvas with no size yet can still be converted back.
        let scale = (width / across).min(height / down).max(1e-6);
        Self {
            scale,
            offset: (
                width / 2.0 - (x + right) as f64 / 2.0 * scale,
                height / 2.0 - (y + bottom) as f64 / 2.0 * scale,
            ),
        }
    }

    pub fn point_to_canvas(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (
            x * self.scale + self.offset.0,
            y * self.scale + self.offset.1,
        )
    }

    pub fn point_to_screen(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (
            (x - self.offset.0) / self.scale,
            (y - self.offset.1) / self.scale,
        )
    }
}

/// The order outputs are drawn in, bottom first: the larger ones below, so that a small
/// output lying on a large one stays in view. Equal areas keep their order.
pub fn draw_order(rects: &[Rect]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..rects.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(i128::from(rects[i].w) * i128::from(rects[i].h)));
    order
}

/// The output seen at a point of the screen: the one drawn last there.
pub fn hit(rects: &[Rect], point: (f64, f64)) -> Option<usize> {
    draw_order(rects)
        .into_iter()
        .rev()
        .find(|&i| rects[i].contains(point))
}

/// Where `moving` snaps to: each direction on its own takes the nearest position within
/// `threshold` screen pixels at which `moving` lies against an edge of another output or
/// flush with one. Only outputs within `threshold` in the other direction count, so a far
/// away one does not pull.
pub fn snap(moving: Rect, others: &[Rect], threshold: i64) -> (i64, i64) {
    let nearest = |from: i64, candidates: &mut dyn Iterator<Item = i64>| {
        candidates
            .filter(|to| (to - from).abs() <= threshold)
            .min_by_key(|to| (to - from).abs())
            .unwrap_or(from)
    };
    let x = nearest(
        moving.x,
        &mut others
            .iter()
            .filter(|o| moving.distance(**o).1 <= threshold)
            .flat_map(|o| [o.x - moving.w, o.right(), o.x, o.right() - moving.w]),
    );
    let y = nearest(
        moving.y,
        &mut others
            .iter()
            .filter(|o| moving.distance(**o).0 <= threshold)
            .flat_map(|o| [o.y - moving.h, o.bottom(), o.y, o.bottom() - moving.h]),
    );
    (x, y)
}

/// Something about an arrangement the user should see. The numbers are positions in the
/// slice given to [`findings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finding {
    /// Both show exactly the same part of the screen.
    Mirrored(usize, usize),
    /// Both show `area`, without being mirrored.
    Overlap { a: usize, b: usize, area: Rect },
    /// Nothing covers the space between the two. `from` is on `a` and `to` on `b`, where
    /// they are closest; `apart` is the empty pixels across and down, both 0 for outputs
    /// that touch at a corner only.
    Gap {
        a: usize,
        b: usize,
        from: (i64, i64),
        to: (i64, i64),
        apart: (i64, i64),
    },
}

fn gap(rects: &[Rect], a: usize, b: usize) -> Finding {
    // The closest coordinates of the two spans; the middle of what they share if they do.
    let closest = |(a, a_end): (i64, i64), (b, b_end): (i64, i64)| {
        if a_end <= b {
            (a_end, b)
        } else if b_end <= a {
            (a, b_end)
        } else {
            let middle = (a.max(b) + a_end.min(b_end)) / 2;
            (middle, middle)
        }
    };
    let (first, second) = (rects[a], rects[b]);
    let x = closest((first.x, first.right()), (second.x, second.right()));
    let y = closest((first.y, first.bottom()), (second.y, second.bottom()));
    Finding::Gap {
        a,
        b,
        from: (x.0, y.0),
        to: (x.1, y.1),
        apart: first.distance(second),
    }
}

/// The space between two outputs that face each other across it, if they do.
fn between(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let across = a.right().min(b.right()) - x;
    let down = a.bottom().min(b.bottom()) - y;
    if down > 0 && across < 0 {
        Some(Rect {
            x: x + across,
            y,
            w: -across,
            h: down,
        })
    } else if across > 0 && down < 0 {
        Some(Rect {
            x,
            y: y + down,
            w: across,
            h: -down,
        })
    } else {
        None
    }
}

/// Which group `i` is in.
fn group(groups: &[usize], i: usize) -> usize {
    if groups[i] == i {
        i
    } else {
        group(groups, groups[i])
    }
}

/// Every mirrored pair, overlap and gap.
///
/// A gap is reported for two outputs facing each other across space no third output
/// reaches into. Where that still leaves outputs cut off from the rest, such as ones
/// placed diagonally, the closest pair between the parts is reported too.
pub fn findings(rects: &[Rect]) -> Vec<Finding> {
    let pairs = || (0..rects.len()).flat_map(|a| (a + 1..rects.len()).map(move |b| (a, b)));
    let mut found = Vec::new();
    let mut groups: Vec<usize> = (0..rects.len()).collect();
    let join = |groups: &mut Vec<usize>, a, b| {
        let (a, b) = (group(groups, a), group(groups, b));
        groups[a] = b;
    };
    for (a, b) in pairs() {
        if rects[a] == rects[b] {
            found.push(Finding::Mirrored(a, b));
        } else if let Some(area) = rects[a].intersection(rects[b]) {
            found.push(Finding::Overlap { a, b, area });
        }
        if rects[a].joins(rects[b]) {
            join(&mut groups, a, b);
        } else if let Some(space) = between(rects[a], rects[b])
            && !rects.iter().any(|r| r.intersection(space).is_some())
        {
            found.push(gap(rects, a, b));
            join(&mut groups, a, b);
        }
    }
    while let Some((a, b)) = pairs()
        .filter(|&(a, b)| group(&groups, a) != group(&groups, b))
        .min_by_key(|&(a, b)| {
            let (x, y) = rects[a].distance(rects[b]);
            i128::from(x).pow(2) + i128::from(y).pow(2)
        })
    {
        found.push(gap(rects, a, b));
        join(&mut groups, a, b);
    }
    found
}

/// The top left corner of what the outputs cover together. Subtracting it from every
/// position makes the layout start at 0,0.
pub fn origin(rects: &[Rect]) -> (i64, i64) {
    (
        rects.iter().map(|r| r.x).min().unwrap_or(0),
        rects.iter().map(|r| r.y).min().unwrap_or(0),
    )
}

#[cfg(test)]
mod tests;
