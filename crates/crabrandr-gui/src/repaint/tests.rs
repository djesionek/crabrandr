//! A window as the screen has it. The software renderer repaints only the parts it takes to
//! have changed, on top of the last frame, so this draws the way its compositor presents and
//! compares with a frame painted from nothing.

use iced::{Color, Element, Font, Pixels, Rectangle, Renderer, Size, Theme, mouse};
use iced_core::renderer::Style;
use iced_graphics::{Viewport, damage};
use iced_runtime::user_interface::{Cache, UserInterface};
use iced_tiny_skia::Layer;

use crate::editor::tests::use_the_bundled_font;

/// A window's buffer, kept from frame to frame.
pub(crate) struct Surface {
    size: Size<u32>,
    theme: Theme,
    renderer: Renderer,
    /// As a window keeps it: the text shaped for one frame is compared with the next.
    cache: Cache,
    pixels: tiny_skia::Pixmap,
    last: Option<Vec<Layer>>,
}

impl Surface {
    pub(crate) fn new(size: Size<u32>) -> Self {
        Self::themed(size, Theme::Light)
    }

    pub(crate) fn themed(size: Size<u32>, theme: Theme) -> Self {
        // Before any text is shaped: another test sets this, for the whole process, and
        // text shaped before and after would differ.
        use_the_bundled_font();
        Self {
            size,
            theme,
            renderer: Renderer::new(Font::with_name("Fira Sans"), Pixels(16.0)),
            cache: Cache::new(),
            pixels: tiny_skia::Pixmap::new(size.width, size.height).unwrap(),
            last: None,
        }
    }

    /// Draws the view and presents it as `iced_tiny_skia::window::compositor::present`
    /// does.
    ///
    /// This is a copy of that function with the buffer age fixed at 1, not a call to it: the
    /// tests catch damage rules changed by an iced upgrade, but not a changed `present()`.
    /// Compare the two when upgrading.
    pub(crate) fn present<M>(&mut self, view: Element<'_, M>) {
        let size = Size::new(self.size.width as f32, self.size.height as f32);
        let cache = std::mem::take(&mut self.cache);
        let mut window = UserInterface::build(view, size, cache, &mut self.renderer);
        window.draw(
            &mut self.renderer,
            &self.theme,
            &Style {
                text_color: Color::BLACK,
            },
            mouse::Cursor::Unavailable,
        );
        self.cache = window.into_cache();

        let all = Rectangle::with_size(size);
        let regions = match &self.last {
            Some(last) => damage::diff(
                last,
                self.renderer.layers(),
                |layer| vec![layer.bounds],
                Layer::damage,
            ),
            None => vec![all],
        };
        if regions.is_empty() {
            return;
        }
        self.last = Some(self.renderer.layers().to_vec());
        let regions = damage::group(regions, all);
        let mut mask = tiny_skia::Mask::new(self.size.width, self.size.height).unwrap();
        self.renderer.draw(
            &mut self.pixels.as_mut(),
            &mut mask,
            &Viewport::with_physical_size(self.size, 1.0),
            &regions,
            Color::WHITE,
        );
    }

    /// The pixels of a part of the window.
    pub(crate) fn part(&self, area: Rectangle) -> Vec<tiny_skia::PremultipliedColorU8> {
        let (left, right) = (area.x as u32, (area.x + area.width) as u32);
        let (top, bottom) = (area.y as u32, (area.y + area.height) as u32);
        (top..bottom)
            .flat_map(|y| (left..right).map(move |x| (x, y)))
            .filter_map(|(x, y)| self.pixels.pixel(x, y))
            .collect()
    }

    /// How many pixels differ from the same view drawn on an empty buffer.
    pub(crate) fn leftovers<M>(&self, view: Element<'_, M>) -> usize {
        let mut fresh = Surface::themed(self.size, self.theme.clone());
        fresh.present(view);
        self.pixels
            .pixels()
            .iter()
            .zip(fresh.pixels.pixels())
            .filter(|(kept, drawn)| kept != drawn)
            .count()
    }
}
