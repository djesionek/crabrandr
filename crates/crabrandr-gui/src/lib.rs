//! The graphical application: the shell the chooser and the editor live in.
//!
//! [`session`] is how the GUI reaches the apply engine; [`app`] is the main window's state
//! and how it changes, [`chooser`] the same for the chooser popup. None needs a window to be
//! tested, so none needs a display.

pub mod app;
pub mod chooser;
pub mod session;
