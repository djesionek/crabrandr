//! A stream that a thread feeds, with what stops the thread when the stream is dropped, so
//! that the thread can sleep and need not look whether anybody still listens (R-Q-1).

use std::{
    pin::Pin,
    task::{Context, Poll},
};

use iced::futures::Stream;

pub(crate) struct Held<S, G> {
    // Field order is drop order: once the guard wakes the thread, nobody listens any more.
    stream: S,
    _guard: G,
}

impl<S, G> Held<S, G> {
    pub(crate) fn new(stream: S, guard: G) -> Self {
        Self {
            stream,
            _guard: guard,
        }
    }
}

impl<S: Stream + Unpin, G: Unpin> Stream for Held<S, G> {
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        Pin::new(&mut self.get_mut().stream).poll_next(cx)
    }
}
