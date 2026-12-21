//! The internal panel's preferred mode in place of a stored mode it does not offer
//! (R-PROF-1), so that a profile works on another laptop.
//!
//! This changes only the resolved layout, the one that is applied and compared with the
//! screen. The stored layout keeps the mode it names.
//!
//! A panel in another size may no longer fit between its neighbours. The outputs that lie
//! wholly right of the panel move across by the difference in width, and those wholly
//! below it move down by the difference in height. The result has to keep the arrangement:
//! no overlap the stored layout did not have, outputs that shared an edge still sharing
//! one, mirrored outputs still covering the same area, and the same space between outputs
//! that face each other across a gap. Where it cannot, nothing is replaced.

use crate::model::{
    ConnectorName, Output, OutputConfig, OutputSettings, Position, RequestedMode, ResolvedLayout,
};

/// A stored mode that was replaced by the panel's preferred mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelMode {
    pub output: ConnectorName,
    /// The mode the layout names, which the panel does not offer.
    pub stored: RequestedMode,
    /// The panel's preferred mode, used instead.
    pub used: RequestedMode,
}

/// The preferred mode cannot take the stored mode's place without breaking the
/// arrangement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelUnfit {
    pub output: ConnectorName,
    pub stored: RequestedMode,
    pub preferred: RequestedMode,
}

/// Gives every internal panel in `layout` whose mode it does not offer its preferred mode,
/// moving the other outputs as described in the [module docs](self). A panel without a
/// preferred mode it offers, and every other output, is left as it is, for the caller's
/// check of the modes to refuse.
///
/// `layout` is changed only on `Ok`.
pub fn use_preferred_modes(
    outputs: &[Output],
    layout: &mut ResolvedLayout,
) -> Result<Vec<PanelMode>, PanelUnfit> {
    let mut fitted = layout.clone();
    let mut replaced = Vec::new();
    for output in outputs.iter().filter(|o| o.connector.is_internal()) {
        let Some(settings) = fitted
            .outputs
            .get(&output.connector)
            .and_then(|config| config.settings().copied())
        else {
            continue;
        };
        if output.offers(&settings.mode) {
            continue;
        }
        let Some(preferred) = output
            .preferred_mode
            .map(RequestedMode::from)
            .filter(|mode| output.offers(mode))
        else {
            continue;
        };
        fitted = resized(&fitted, &output.connector, preferred).ok_or_else(|| PanelUnfit {
            output: output.connector.clone(),
            stored: settings.mode,
            preferred,
        })?;
        replaced.push(PanelMode {
            output: output.connector.clone(),
            stored: settings.mode,
            used: preferred,
        });
    }
    *layout = fitted;
    Ok(replaced)
}

/// `layout` with `panel` in `mode` and its neighbours moved along; `None` if that does not
/// keep the arrangement.
fn resized(
    layout: &ResolvedLayout,
    panel: &ConnectorName,
    mode: RequestedMode,
) -> Option<ResolvedLayout> {
    let old = Rect::of(layout.outputs.get(panel)?.settings()?);
    let mut result = layout.clone();
    let mut new = old;
    if let Some(OutputConfig::Enabled(settings)) = result.outputs.get_mut(panel) {
        settings.mode = mode;
        new = Rect::of(settings);
    }
    for (connector, config) in &mut result.outputs {
        let OutputConfig::Enabled(settings) = config else {
            continue;
        };
        if connector == panel {
            continue;
        }
        let Position { x, y } = settings.position;
        if i64::from(x) >= old.right() {
            settings.position.x = i32::try_from(i64::from(x) + new.w - old.w).ok()?;
        }
        if i64::from(y) >= old.bottom() {
            settings.position.y = i32::try_from(i64::from(y) + new.h - old.h).ok()?;
        }
    }
    keeps_arrangement(&rects(layout), &rects(&result)).then_some(result)
}

/// The rectangles of the enabled outputs, in connector order.
fn rects(layout: &ResolvedLayout) -> Vec<Rect> {
    layout
        .outputs
        .values()
        .filter_map(|config| config.settings().map(Rect::of))
        .collect()
}

/// Whether `after`, the same outputs as `before` in the same order, adds no overlap, keeps
/// shared edges and mirrors, and leaves every gap between facing outputs as wide as it was.
fn keeps_arrangement(before: &[Rect], after: &[Rect]) -> bool {
    (0..before.len()).all(|a| {
        (a + 1..before.len()).all(|b| {
            let (was, is) = ((before[a], before[b]), (after[a], after[b]));
            (was.0.overlaps(was.1) || !is.0.overlaps(is.1))
                && (!was.0.adjoins(was.1) || is.0.adjoins(is.1))
                && (was.0 != was.1 || is.0 == is.1)
                && gap(before, a, b) == gap(after, a, b)
        })
    })
}

/// The width of the empty space between two outputs that face each other: their spans
/// overlap on one axis, they are apart on the other, and no third output reaches into the
/// space between them.
fn gap(rects: &[Rect], a: usize, b: usize) -> Option<i64> {
    let (a, b) = (rects[a], rects[b]);
    let across = (a.x.max(b.x), a.right().min(b.right()));
    let down = (a.y.max(b.y), a.bottom().min(b.bottom()));
    let (space, width) = if down.0 < down.1 && across.0 > across.1 {
        let space = Rect {
            x: across.1,
            y: down.0,
            w: across.0 - across.1,
            h: down.1 - down.0,
        };
        (space, space.w)
    } else if across.0 < across.1 && down.0 > down.1 {
        let space = Rect {
            x: across.0,
            y: down.1,
            w: across.1 - across.0,
            h: down.0 - down.1,
        };
        (space, space.h)
    } else {
        return None;
    };
    (!rects.iter().any(|r| r.overlaps(space))).then_some(width)
}

/// The screen area an output covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rect {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
}

impl Rect {
    fn of(settings: &OutputSettings) -> Self {
        let (w, h) = settings.footprint();
        Self {
            x: settings.position.x.into(),
            y: settings.position.y.into(),
            w,
            h,
        }
    }

    fn right(self) -> i64 {
        self.x + self.w
    }

    fn bottom(self) -> i64 {
        self.y + self.h
    }

    fn overlaps(self, other: Self) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    /// Whether the two share a piece of an edge without overlapping.
    fn adjoins(self, other: Self) -> bool {
        let across = self.right().min(other.right()) - self.x.max(other.x);
        let down = self.bottom().min(other.bottom()) - self.y.max(other.y);
        (across == 0 && down > 0) || (down == 0 && across > 0)
    }
}

#[cfg(test)]
mod tests;
