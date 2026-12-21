//! The graphical application: the shell the chooser and the editor live in.
//!
//! [`session`] is how the GUI reaches the apply engine; [`app`] is the window's state and
//! how it changes. Neither needs a window, so both are tested without a display.

pub mod app;
pub mod session;
