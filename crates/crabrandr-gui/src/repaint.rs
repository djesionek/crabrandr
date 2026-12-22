//! Whole-window repainting, so that nothing drawn earlier stays on the screen (issue #174).
//!
//! The software renderer repaints only what it takes to have changed, on top of the last
//! frame, and takes that to be less than it is: it leaves out the width of a stroke, all of
//! a level or upright line, and the part of a text before its anchor, such as the upper
//! half of a dropdown's vertically centred value. Old pixels stay there until a resize.
//!
//! It takes any canvas drawing that is not cached to have changed, whatever it holds. So
//! [`whole`] puts one that spans the window under the view, which draws nothing that can
//! be seen, and all of the window is repainted whenever a frame is drawn.

use iced::{
    Color, Element, Length, Point, Rectangle, Renderer, Size, Theme, mouse,
    widget::{Stack, canvas},
};

#[cfg(test)]
pub(crate) mod tests;

/// `view`, repainted whole whenever a frame of it is drawn.
pub(crate) fn whole<'a, Message: 'a>(
    view: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let under = canvas(Unseen).width(Length::Fill).height(Length::Fill);
    Stack::new().push(view).push_under(under).into()
}

struct Unseen;

impl<Message> canvas::Program<Message> for Unseen {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        // What is repainted are the bounds of the drawing: two corners span the window as well
        // as a fill of all of it, which would be the dearest thing in a frame.
        let corners = canvas::Path::new(|path| {
            let dot = Size::new(1.0, 1.0);
            path.rectangle(Point::ORIGIN, dot);
            path.rectangle(Point::new(bounds.width - 1.0, bounds.height - 1.0), dot);
        });
        frame.fill(&corners, Color::TRANSPARENT);
        vec![frame.into_geometry()]
    }
}
