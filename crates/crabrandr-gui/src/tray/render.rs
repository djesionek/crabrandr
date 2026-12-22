//! Drawing the icon and the menu on the client, with `cosmic-text` and `tiny-skia`: the X
//! server's own fonts are bitmaps that do not scale.

use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, Wrap};
use tiny_skia::{
    Color, FillRule, Paint, PathBuilder, Pixmap, PremultipliedColorU8, Rect as Area, Transform,
};

use super::menu::Entry;

/// Menu text size at 96 DPI, in pixels.
const TEXT: f32 = 14.0;
/// The widest a label is drawn, at 96 DPI.
const WIDEST: f32 = 420.0;
const NARROWEST: f32 = 180.0;

const BACKGROUND: (u8, u8, u8) = (0x22, 0x22, 0x22);
const HIGHLIGHT: (u8, u8, u8) = (0x28, 0x55, 0x77);
const LINE: (u8, u8, u8) = (0x55, 0x55, 0x55);
const FOREGROUND: (u8, u8, u8) = (0xee, 0xee, 0xee);
const DIM: (u8, u8, u8) = (0x99, 0x99, 0x99);

/// Where the rows of a menu are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    /// Top and bottom of each row.
    pub rows: Vec<(u32, u32)>,
}

impl Layout {
    /// The row at `y`.
    pub fn row_at(&self, y: i32) -> Option<usize> {
        let y = u32::try_from(y).ok()?;
        self.rows
            .iter()
            .position(|&(top, bottom)| (top..bottom).contains(&y))
    }
}

pub struct Renderer {
    fonts: FontSystem,
    cache: SwashCache,
    scale: f32,
}

impl Renderer {
    /// With the system's fonts, scaled for `dpi`. `None` when there is no font at all,
    /// without which `cosmic-text` cannot shape anything.
    pub fn new(dpi: f32) -> Option<Self> {
        Self::with_fonts(FontSystem::new(), dpi)
    }

    pub fn with_fonts(fonts: FontSystem, dpi: f32) -> Option<Self> {
        fonts.db().faces().next()?;
        Some(Self {
            fonts,
            cache: SwashCache::new(),
            scale: (dpi / 96.0).clamp(0.5, 4.0),
        })
    }

    fn px(&self, at_96: f32) -> u32 {
        (at_96 * self.scale).round().max(1.0) as u32
    }

    /// One line of text and how wide it is.
    fn shape(&mut self, label: &str) -> (Buffer, f32) {
        let size = TEXT * self.scale;
        let mut buffer = Buffer::new(&mut self.fonts, Metrics::new(size, size * 1.4));
        buffer.set_wrap(&mut self.fonts, Wrap::None);
        buffer.set_size(&mut self.fonts, None, None);
        // A label is one row, whatever a profile name or an error holds.
        let line: String = label
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let attrs = Attrs::new().family(Family::SansSerif);
        buffer.set_text(&mut self.fonts, &line, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.fonts, false);
        let width = buffer
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0, f32::max);
        (buffer, width)
    }

    pub fn layout(&mut self, entries: &[Entry]) -> Layout {
        let widest = entries
            .iter()
            .map(|entry| self.shape(&entry.label).1)
            .fold(0.0, f32::max);
        let inner = widest.clamp(NARROWEST * self.scale, WIDEST * self.scale);
        let width = inner.ceil() as u32 + 2 * self.px(12.0);
        let row = self.px(24.0);
        let mut y = self.px(4.0);
        let rows = entries
            .iter()
            .map(|entry| {
                if entry.separated {
                    y += self.px(7.0);
                }
                let top = y;
                y += row;
                (top, y)
            })
            .collect();
        Layout {
            width,
            height: y + self.px(4.0),
            rows,
        }
    }

    pub fn menu(
        &mut self,
        entries: &[Entry],
        layout: &Layout,
        selected: Option<usize>,
    ) -> Option<Pixmap> {
        let mut pixmap = Pixmap::new(layout.width, layout.height)?;
        pixmap.fill(opaque(BACKGROUND));
        let width = layout.width as f32;
        for (index, (entry, &(top, bottom))) in entries.iter().zip(&layout.rows).enumerate() {
            if entry.separated {
                let above = top.saturating_sub(self.px(4.0)) as f32;
                fill(&mut pixmap, 0.0, above, width, 1.0, LINE);
            }
            let active = entry.action.is_some();
            if selected == Some(index) && active {
                let height = (bottom - top) as f32;
                fill(&mut pixmap, 0.0, top as f32, width, height, HIGHLIGHT);
            }
            let colour = if active { FOREGROUND } else { DIM };
            let (buffer, _) = self.shape(&entry.label);
            let left = self.px(12.0) as i32;
            let line = buffer.metrics().line_height;
            let down = top as i32 + (((bottom - top) as f32 - line) / 2.0).round() as i32;
            let end = (layout.width - self.px(12.0)) as i32;
            buffer.draw(
                &mut self.fonts,
                &mut self.cache,
                cosmic_text::Color::rgb(colour.0, colour.1, colour.2),
                |x, y, w, h, color| {
                    let (x, y) = (x + left, y + down);
                    for dy in 0..h as i32 {
                        for dx in 0..w as i32 {
                            if x + dx < end {
                                blend(&mut pixmap, x + dx, y + dy, color);
                            }
                        }
                    }
                },
            );
        }
        // A border sets the menu off from a dark window below it.
        let height = layout.height as f32;
        fill(&mut pixmap, 0.0, 0.0, width, 1.0, LINE);
        fill(&mut pixmap, 0.0, height - 1.0, width, 1.0, LINE);
        fill(&mut pixmap, 0.0, 0.0, 1.0, height, LINE);
        fill(&mut pixmap, width - 1.0, 0.0, 1.0, height, LINE);
        Some(pixmap)
    }
}

/// The pixels as the server takes them for a 24 bit deep window with 32 bits a pixel.
pub fn server_bytes(pixels: &[PremultipliedColorU8], most_significant_first: bool) -> Vec<u8> {
    pixels
        .iter()
        .flat_map(|p| {
            let value = u32::from(p.red()) << 16 | u32::from(p.green()) << 8 | u32::from(p.blue());
            if most_significant_first {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            }
        })
        .collect()
}

/// The premultiplied pixels as the server takes them for a 32 bit deep window that has an
/// alpha channel (an ARGB visual).
pub fn argb_bytes(pixels: &[PremultipliedColorU8], most_significant_first: bool) -> Vec<u8> {
    pixels
        .iter()
        .flat_map(|p| {
            let value = u32::from(p.alpha()) << 24
                | u32::from(p.red()) << 16
                | u32::from(p.green()) << 8
                | u32::from(p.blue());
            if most_significant_first {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            }
        })
        .collect()
}

/// The pixels laid over `background`, the bytes the server gave for the window's own area
/// (a window with 32 bits a pixel): opaque pixels. Where there is no usable background the
/// pixels go over black.
pub fn over_background(
    pixels: &[PremultipliedColorU8],
    background: &[u8],
    most_significant_first: bool,
) -> Vec<PremultipliedColorU8> {
    let usable = background.len() == pixels.len() * 4;
    pixels
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let under = match background.get(i * 4..i * 4 + 4) {
                Some(&[a, b, c, d]) if usable => {
                    let bytes = [a, b, c, d];
                    if most_significant_first {
                        u32::from_be_bytes(bytes)
                    } else {
                        u32::from_le_bytes(bytes)
                    }
                }
                _ => 0,
            };
            let rest = 255 - u32::from(p.alpha());
            let mix = |over: u8, shift: u32| {
                (u32::from(over) + (under >> shift & 0xff) * rest / 255).min(255) as u8
            };
            let (r, g, b) = (mix(p.red(), 16), mix(p.green(), 8), mix(p.blue(), 0));
            PremultipliedColorU8::from_rgba(r, g, b, 255)
                .unwrap_or(PremultipliedColorU8::TRANSPARENT)
        })
        .collect()
}

fn opaque((r, g, b): (u8, u8, u8)) -> Color {
    Color::from_rgba8(r, g, b, 0xff)
}

fn fill(pixmap: &mut Pixmap, x: f32, y: f32, width: f32, height: f32, colour: (u8, u8, u8)) {
    let Some(area) = Area::from_xywh(x, y, width.max(1.0), height.max(1.0)) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(opaque(colour));
    paint.anti_alias = false;
    pixmap.fill_path(
        &PathBuilder::from_rect(area),
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

/// Puts `color`, with its coverage as alpha, over the opaque pixel at `x`, `y`.
fn blend(pixmap: &mut Pixmap, x: i32, y: i32, color: cosmic_text::Color) {
    let (width, height) = (pixmap.width() as i32, pixmap.height() as i32);
    if !(0..width).contains(&x) || !(0..height).contains(&y) {
        return;
    }
    let pixel = &mut pixmap.pixels_mut()[(y * width + x) as usize];
    let alpha = u32::from(color.a());
    let mix = |over: u8, under: u8| {
        ((u32::from(over) * alpha + u32::from(under) * (255 - alpha)) / 255) as u8
    };
    let mixed = PremultipliedColorU8::from_rgba(
        mix(color.r(), pixel.red()),
        mix(color.g(), pixel.green()),
        mix(color.b(), pixel.blue()),
        0xff,
    );
    if let Some(mixed) = mixed {
        *pixel = mixed;
    }
}
